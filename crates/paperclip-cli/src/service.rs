//! `service install|uninstall|start|stop|restart|status|logs` core.
//!
//! Renderers are byte-identical ports of upstream
//! `cli/src/services/service-manager.ts` (opened bodies: escaping
//! `:57`–`:70`, names `:119`–`:125`, systemd unit `:127`–`:150`,
//! launchd plist `:152`–`:178`, write-if-changed `:180`–`:203`,
//! manager argv sequences `:205`–`:345`, detection `:349`–`:361`).
//! Execution goes through an injectable [`CommandRunner`] (argv
//! arrays only, never shell strings); production runs
//! `systemctl`/`launchctl`/`journalctl`/`loginctl`/`tail` directly.
//! Tests use a fake runner and temp HOME only — never the real
//! supervisor.

use std::path::{Path, PathBuf};

/// Marker line 2 of every managed shim (upstream `install-store.ts:6`).
pub const MANAGED_SHIM_MARKER: &str = "paperclipai managed install shim v1";

/// Validate an instance id: `[A-Za-z0-9_-]+` (contract section 8.1).
pub fn validate_instance_id(instance_id: &str) -> anyhow::Result<String> {
    let value = instance_id.trim();
    if value.is_empty()
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        anyhow::bail!("invalid instance id {instance_id:?}: expected [A-Za-z0-9_-]+");
    }
    Ok(value.to_owned())
}

/// systemd escaping (upstream `:57`–`:66`): reject CR/LF, then
/// `\` -> `\\`, `"` -> `\"`, `$` -> `$$`, `%` -> `%%`.
pub fn escape_systemd(value: &str) -> anyhow::Result<String> {
    if value.contains(['\r', '\n']) {
        anyhow::bail!("systemd service values must not contain line breaks");
    }
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '$' => out.push_str("$$"),
            '%' => out.push_str("%%"),
            other => out.push(other),
        }
    }
    Ok(out)
}

/// XML entity escaping (upstream `:68`–`:70`), `&` first.
pub fn escape_xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// `paperclipai.service` / `paperclipai-<id>.service` (upstream `:119`–`:121`).
pub fn systemd_service_name(instance_id: &str) -> String {
    if instance_id == "default" {
        "paperclipai.service".to_owned()
    } else {
        format!("paperclipai-{instance_id}.service")
    }
}

pub fn launchd_service_name(instance_id: &str) -> String {
    if instance_id == "default" {
        "ing.paperclip.paperclipai".to_owned()
    } else {
        format!("ing.paperclip.paperclipai.{instance_id}")
    }
}

/// `$PAPERCLIP_SHIM_PATH` else `<user-home>/.local/bin/paperclipai`
/// (upstream `:76`–`:78`).
pub fn resolve_shim_path(user_home: &Path) -> PathBuf {
    if let Ok(value) = std::env::var("PAPERCLIP_SHIM_PATH")
        && !value.trim().is_empty()
    {
        return PathBuf::from(value.trim());
    }
    user_home.join(".local").join("bin").join("paperclipai")
}

/// Byte-identical systemd unit (upstream `:127`–`:150`).
pub fn render_systemd_unit(
    instance_id: &str,
    shim_path: &Path,
    home_dir: &Path,
) -> anyhow::Result<String> {
    let instance = escape_systemd(instance_id)?;
    let shim = escape_systemd(&shim_path.display().to_string())?;
    let home = escape_systemd(&home_dir.display().to_string())?;
    Ok(format!(
        "[Unit]\nDescription=Paperclip AI ({instance})\nAfter=network.target\nStartLimitIntervalSec=60\nStartLimitBurst=5\n\n[Service]\nType=notify\nNotifyAccess=all\nKillMode=mixed\nExecStart=\"{shim}\" run --instance \"{instance}\"\nEnvironment=\"PAPERCLIP_SERVICE_MANAGED=1\"\nEnvironment=\"PAPERCLIP_INSTANCE_ID={instance}\"\nEnvironment=\"PAPERCLIP_HOME={home}\"\nWorkingDirectory=%h\nRestart=always\nRestartSec=5\nTimeoutStopSec=300\n\n[Install]\nWantedBy=default.target\n"
    ))
}

/// Byte-identical launchd plist (upstream `:152`–`:178`).
pub fn render_launchd_plist(
    instance_id: &str,
    shim_path: &Path,
    home_dir: &Path,
    stdout_path: &Path,
    stderr_path: &Path,
) -> String {
    let label = escape_xml(&launchd_service_name(instance_id));
    let shim = escape_xml(&shim_path.display().to_string());
    let instance = escape_xml(instance_id);
    let home = escape_xml(&home_dir.display().to_string());
    let stdout = escape_xml(&stdout_path.display().to_string());
    let stderr = escape_xml(&stderr_path.display().to_string());
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n  <key>Label</key><string>{label}</string>\n  <key>ProgramArguments</key>\n  <array>\n    <string>{shim}</string><string>run</string><string>--instance</string><string>{instance}</string>\n  </array>\n  <key>EnvironmentVariables</key>\n  <dict>\n    <key>PAPERCLIP_SERVICE_MANAGED</key><string>1</string>\n    <key>PAPERCLIP_INSTANCE_ID</key><string>{instance}</string>\n    <key>PAPERCLIP_HOME</key><string>{home}</string>\n  </dict>\n  <key>RunAtLoad</key><true/>\n  <key>KeepAlive</key><true/>\n  <key>ThrottleInterval</key><integer>5</integer>\n  <key>ExitTimeOut</key><integer>300</integer>\n  <key>StandardOutPath</key><string>{stdout}</string>\n  <key>StandardErrorPath</key><string>{stderr}</string>\n</dict>\n</plist>\n"
    )
}

#[cfg(unix)]
fn current_uid() -> Option<u32> {
    // SAFETY: getuid has no preconditions and cannot fail.
    Some(unsafe { libc::getuid() })
}

#[cfg(not(unix))]
fn current_uid() -> Option<u32> {
    None
}

/// Write `contents` to `path` only when changed (upstream `:180`–`:203`):
/// parent dir `0700`, refuse symlink/non-dir/wrong-owner directory and
/// symlink/non-file/hardlinked/wrong-owner existing file, loud; `0644`
/// via tmp+rename. Returns `changed`.
pub fn write_if_changed(path: &Path, contents: &str) -> anyhow::Result<bool> {
    use anyhow::Context as _;
    let directory = path.parent().ok_or_else(|| {
        anyhow::anyhow!("service definition path has no parent: {}", path.display())
    })?;
    std::fs::create_dir_all(directory)
        .with_context(|| format!("cannot create {}", directory.display()))?;
    let dir_meta = std::fs::symlink_metadata(directory)
        .with_context(|| format!("cannot stat {}", directory.display()))?;
    let dir_type = dir_meta.file_type();
    if !dir_type.is_dir() || dir_type.is_symlink() {
        anyhow::bail!(
            "Refusing to write service definition through unsafe directory {}.",
            directory.display()
        );
    }
    #[cfg(unix)]
    if let Some(uid) = current_uid()
        && std::os::unix::fs::MetadataExt::uid(&dir_meta) != uid
    {
        anyhow::bail!(
            "Refusing to write service definition in directory not owned by the current user: {}.",
            directory.display()
        );
    }
    // Tighten only after the directory passed the symlink/owner
    // refusals above: chmod first would retarget a planted symlink.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700));
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            let file_type = meta.file_type();
            #[cfg(unix)]
            let hardlinked = std::os::unix::fs::MetadataExt::nlink(&meta) > 1;
            #[cfg(not(unix))]
            let hardlinked = false;
            if !file_type.is_file() || file_type.is_symlink() || hardlinked {
                anyhow::bail!(
                    "Refusing to replace unsafe service definition {}.",
                    path.display()
                );
            }
            #[cfg(unix)]
            if let Some(uid) = current_uid()
                && std::os::unix::fs::MetadataExt::uid(&meta) != uid
            {
                anyhow::bail!(
                    "Refusing to replace service definition not owned by the current user: {}.",
                    path.display()
                );
            }
            let current = std::fs::read_to_string(path)
                .with_context(|| format!("cannot read {}", path.display()))?;
            if current == contents {
                return Ok(false);
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(e).with_context(|| format!("cannot stat {}", path.display()));
        }
    }
    let tmp_name = format!(
        ".{}.tmp-{}",
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "service".to_owned()),
        std::process::id()
    );
    let tmp_path = directory.join(tmp_name);
    let write_result = (|| -> anyhow::Result<()> {
        #[cfg(unix)]
        {
            use std::io::Write as _;
            use std::os::unix::fs::OpenOptionsExt as _;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o644)
                .open(&tmp_path)
                .with_context(|| format!("cannot create {}", tmp_path.display()))?;
            file.write_all(contents.as_bytes())
                .with_context(|| format!("cannot write {}", tmp_path.display()))?;
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&tmp_path, contents)
                .with_context(|| format!("cannot write {}", tmp_path.display()))?;
        }
        std::fs::rename(&tmp_path, path)
            .with_context(|| format!("cannot install {}", path.display()))?;
        Ok(())
    })();
    if tmp_path.exists() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    write_result?;
    Ok(true)
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

/// Managed shim contents exec'ing the real binary (adapted from
/// upstream `install-store.ts:408` shape: marker line 2, PATH pin,
/// `exec '<runtime>' '<entrypoint>' "$@"`; the Rust build has a
/// single binary, so runtime == entrypoint == current exe).
pub fn render_managed_shim(exe: &Path) -> String {
    let exe_text = exe.display().to_string();
    let exe_dir = exe
        .parent()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    format!(
        "#!/bin/sh\n# {MANAGED_SHIM_MARKER}\nset -eu\nexport PATH={}:\"${{PATH:-/usr/local/bin:/usr/bin:/bin}}\"\nexec {} \"$@\"\n",
        shell_quote(&exe_dir),
        shell_quote(&exe_text),
    )
}

/// True when `contents` is a managed shim (marker line 2 and an
/// `exec '...' "$@"` line, upstream `isManagedShimContents` adapted).
pub fn is_managed_shim_contents(contents: &str) -> bool {
    let lines: Vec<&str> = contents.split('\n').collect();
    lines.len() == 6
        && lines[0] == "#!/bin/sh"
        && lines[1] == format!("# {MANAGED_SHIM_MARKER}").as_str()
        && lines[2] == "set -eu"
        && lines[3].starts_with("export PATH='")
        && lines[4].starts_with("exec '")
        && lines[4].ends_with("' \"$@\"")
        && lines[5].is_empty()
}

/// Ensure the managed shim at `shim_path` execs `exe`. An existing
/// non-managed file is a loud refusal (never overwrite).
pub fn ensure_shim(shim_path: &Path, exe: &Path) -> anyhow::Result<bool> {
    use anyhow::Context as _;
    if let Ok(existing) = std::fs::read_to_string(shim_path)
        && !is_managed_shim_contents(&existing)
    {
        anyhow::bail!(
            "refusing to overwrite non-managed file at shim path {} (not a paperclipai managed shim)",
            shim_path.display()
        );
    }
    if let Some(parent) = shim_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let contents = render_managed_shim(exe);
    let changed = write_if_changed(shim_path, &contents)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(shim_path, std::fs::Permissions::from_mode(0o755));
    }
    Ok(changed)
}

/// Marker-verified managed-shim removal. Returns true when a managed
/// shim was removed; a missing file is also true (already gone); a
/// non-managed file is left untouched and returns false.
pub fn remove_managed_shim(shim_path: &Path) -> bool {
    match std::fs::read_to_string(shim_path) {
        Ok(contents) => {
            if !is_managed_shim_contents(&contents) {
                return false;
            }
            std::fs::remove_file(shim_path).is_ok()
        }
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

/// Injectable command execution (argv arrays, never shell strings).
pub trait CommandRunner {
    /// Run `program` with `args`; `inherit` streams stdout/stderr to
    /// this process instead of capturing.
    fn run(&self, program: &str, args: &[&str], inherit: bool) -> Result<CommandOutput, String>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub stdout: String,
    pub stderr: String,
}

/// Production runner: `execFile` semantics (upstream `:44`–`:55`).
pub struct ProcessRunner;

impl CommandRunner for ProcessRunner {
    fn run(&self, program: &str, args: &[&str], inherit: bool) -> Result<CommandOutput, String> {
        let mut command = std::process::Command::new(program);
        command.args(args);
        if inherit {
            command.stdin(std::process::Stdio::inherit());
            let status = command
                .status()
                .map_err(|e| format!("failed to run {program}: {e}"))?;
            if status.success() {
                Ok(CommandOutput {
                    stdout: String::new(),
                    stderr: String::new(),
                })
            } else {
                Err(format!("{program} exited with {status}"))
            }
        } else {
            let output = command
                .output()
                .map_err(|e| format!("failed to run {program}: {e}"))?;
            if output.status.success() {
                Ok(CommandOutput {
                    stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                })
            } else {
                Err(format!(
                    "{program} {} exited with {}: {}",
                    args.join(" "),
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                ))
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServicePlatform {
    Systemd,
    Launchd,
}

impl ServicePlatform {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Systemd => "systemd",
            Self::Launchd => "launchd",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ServiceStatus {
    pub platform: ServicePlatform,
    pub service_name: String,
    pub installed: bool,
    pub active: bool,
    pub enabled: bool,
    pub pid: Option<i64>,
    pub detail: Option<String>,
    pub linger: Option<bool>,
}

impl ServiceStatus {
    pub fn to_json(&self) -> serde_json::Value {
        let mut value = serde_json::json!({
            "platform": self.platform.as_str(),
            "serviceName": self.service_name,
            "installed": self.installed,
            "active": self.active,
            "enabled": self.enabled,
            "pid": self.pid,
        });
        if let Some(detail) = &self.detail {
            value["detail"] = serde_json::json!(detail);
        }
        if let Some(linger) = self.linger {
            value["linger"] = serde_json::json!(linger);
        }
        value
    }
}

pub struct ServiceManager<'a> {
    pub platform: ServicePlatform,
    pub instance_id: String,
    pub service_name: String,
    pub definition_path: PathBuf,
    pub shim_path: PathBuf,
    pub home_dir: PathBuf,
    pub stdout_path: PathBuf,
    pub stderr_path: PathBuf,
    runner: &'a dyn CommandRunner,
}

impl<'a> ServiceManager<'a> {
    pub fn new(
        platform: ServicePlatform,
        instance_id: &str,
        user_home: &Path,
        home_dir: &Path,
        shim_path: PathBuf,
        runner: &'a dyn CommandRunner,
    ) -> Self {
        let (service_name, definition_path) = match platform {
            ServicePlatform::Systemd => {
                let name = systemd_service_name(instance_id);
                let path = user_home
                    .join(".config")
                    .join("systemd")
                    .join("user")
                    .join(&name);
                (name, path)
            }
            ServicePlatform::Launchd => {
                let name = launchd_service_name(instance_id);
                let path = user_home
                    .join("Library")
                    .join("LaunchAgents")
                    .join(format!("{name}.plist"));
                (name, path)
            }
        };
        let log_dir = home_dir.join("instances").join(instance_id).join("logs");
        Self {
            platform,
            instance_id: instance_id.to_owned(),
            service_name,
            definition_path,
            shim_path,
            home_dir: home_dir.to_path_buf(),
            stdout_path: log_dir.join("service.log"),
            stderr_path: log_dir.join("service.err.log"),
            runner,
        }
    }

    pub fn render_definition(&self) -> anyhow::Result<String> {
        match self.platform {
            ServicePlatform::Systemd => {
                render_systemd_unit(&self.instance_id, &self.shim_path, &self.home_dir)
            }
            ServicePlatform::Launchd => Ok(render_launchd_plist(
                &self.instance_id,
                &self.shim_path,
                &self.home_dir,
                &self.stdout_path,
                &self.stderr_path,
            )),
        }
    }

    fn run(&self, program: &str, args: &[&str]) -> anyhow::Result<CommandOutput> {
        self.runner
            .run(program, args, false)
            .map_err(|e| anyhow::anyhow!("{e}"))
    }

    fn run_inherit(&self, program: &str, args: &[&str]) -> anyhow::Result<()> {
        self.runner
            .run(program, args, true)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(())
    }

    fn run_best_effort(&self, program: &str, args: &[&str]) {
        let _ = self.runner.run(program, args, false);
    }

    fn launchd_domain(&self) -> String {
        format!("gui/{}", current_uid().unwrap_or(0))
    }

    fn launchd_target(&self) -> String {
        format!("{}/{}", self.launchd_domain(), self.service_name)
    }

    /// systemd `ensureCurrent` (upstream `:227`–`:231`).
    fn systemd_ensure_current(&self) -> anyhow::Result<bool> {
        let changed = write_if_changed(&self.definition_path, &self.render_definition()?)?;
        if changed {
            self.run("systemctl", &["--user", "daemon-reload"])?;
        }
        Ok(changed)
    }

    fn is_enabled_launchd(&self) -> bool {
        match self.runner.run(
            "launchctl",
            &["print-disabled", &self.launchd_domain()],
            false,
        ) {
            Ok(out) => !out
                .stdout
                .contains(&format!("\"{}\" => true", self.service_name)),
            Err(_) => false,
        }
    }

    fn linger_status(&self) -> Option<bool> {
        let user = current_uid()
            .map(|uid| uid.to_string())
            .or_else(|| std::env::var("USER").ok())
            .filter(|u| !u.trim().is_empty())?;
        match self.runner.run(
            "loginctl",
            &["show-user", &user, "--property=Linger", "--value"],
            false,
        ) {
            Ok(out) => Some(out.stdout.trim() == "yes"),
            Err(_) => None,
        }
    }

    pub fn install(&self, start_now: bool, start_on_login: bool) -> anyhow::Result<bool> {
        match self.platform {
            ServicePlatform::Systemd => {
                let changed = self.systemd_ensure_current()?;
                if start_on_login {
                    self.run("systemctl", &["--user", "enable", &self.service_name])?;
                } else {
                    self.run_best_effort("systemctl", &["--user", "disable", &self.service_name]);
                }
                if start_now {
                    self.start()?;
                }
                Ok(changed)
            }
            ServicePlatform::Launchd => {
                if let Some(parent) = self.stdout_path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let changed = write_if_changed(&self.definition_path, &self.render_definition()?)?;
                if changed {
                    self.run_best_effort("launchctl", &["bootout", &self.launchd_target()]);
                }
                self.run(
                    "launchctl",
                    &[
                        if start_on_login { "enable" } else { "disable" },
                        &self.launchd_target(),
                    ],
                )?;
                if (start_on_login || start_now)
                    && self
                        .runner
                        .run(
                            "launchctl",
                            &[
                                "bootstrap",
                                &self.launchd_domain(),
                                &self.definition_path.display().to_string(),
                            ],
                            false,
                        )
                        .is_err()
                {
                    self.run("launchctl", &["kickstart", "-k", &self.launchd_target()])?;
                }
                if !start_now {
                    let _ = self.stop();
                }
                Ok(changed)
            }
        }
    }

    pub fn uninstall(&self) -> anyhow::Result<()> {
        match self.platform {
            ServicePlatform::Systemd => {
                if self.status().active {
                    self.stop()?;
                }
                self.run_best_effort("systemctl", &["--user", "disable", &self.service_name]);
                match std::fs::remove_file(&self.definition_path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
                self.run("systemctl", &["--user", "daemon-reload"])?;
                self.run_best_effort("systemctl", &["--user", "reset-failed", &self.service_name]);
                Ok(())
            }
            ServicePlatform::Launchd => {
                self.run_best_effort("launchctl", &["bootout", &self.launchd_target()]);
                self.run_best_effort("launchctl", &["disable", &self.launchd_target()]);
                match std::fs::remove_file(&self.definition_path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
                Ok(())
            }
        }
    }

    pub fn start(&self) -> anyhow::Result<()> {
        match self.platform {
            ServicePlatform::Systemd => {
                self.systemd_ensure_current()?;
                self.run("systemctl", &["--user", "start", &self.service_name])?;
                Ok(())
            }
            ServicePlatform::Launchd => {
                self.install(true, self.is_enabled_launchd())?;
                Ok(())
            }
        }
    }

    pub fn stop(&self) -> anyhow::Result<()> {
        match self.platform {
            ServicePlatform::Systemd => {
                self.run("systemctl", &["--user", "stop", &self.service_name])?;
                Ok(())
            }
            ServicePlatform::Launchd => {
                self.run("launchctl", &["bootout", &self.launchd_target()])?;
                Ok(())
            }
        }
    }

    pub fn restart(&self) -> anyhow::Result<()> {
        match self.platform {
            ServicePlatform::Systemd => {
                self.systemd_ensure_current()?;
                self.run("systemctl", &["--user", "restart", &self.service_name])?;
                Ok(())
            }
            ServicePlatform::Launchd => {
                write_if_changed(&self.definition_path, &self.render_definition()?)?;
                self.run("launchctl", &["kickstart", "-k", &self.launchd_target()])?;
                Ok(())
            }
        }
    }

    pub fn enable_linger(&self) -> anyhow::Result<()> {
        let username = std::env::var("USER")
            .ok()
            .filter(|u| !u.trim().is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!("cannot determine username for loginctl enable-linger")
            })?;
        self.run("loginctl", &["enable-linger", &username])?;
        Ok(())
    }

    pub fn status(&self) -> ServiceStatus {
        match self.platform {
            ServicePlatform::Systemd => self.status_systemd(),
            ServicePlatform::Launchd => self.status_launchd(),
        }
    }

    fn status_systemd(&self) -> ServiceStatus {
        let output = match self.runner.run(
            "systemctl",
            &[
                "--user",
                "show",
                &self.service_name,
                "--property=LoadState,ActiveState,UnitFileState,MainPID",
            ],
            false,
        ) {
            Ok(out) => out.stdout,
            Err(_) => {
                return ServiceStatus {
                    platform: self.platform,
                    service_name: self.service_name.clone(),
                    installed: false,
                    active: false,
                    enabled: false,
                    pid: None,
                    detail: None,
                    linger: self.linger_status(),
                };
            }
        };
        let mut values = std::collections::HashMap::new();
        for line in output.lines() {
            if let Some((key, value)) = line.split_once('=') {
                values.insert(key, value);
            }
        }
        let pid = values
            .get("MainPID")
            .and_then(|v| v.trim().parse::<i64>().ok())
            .filter(|pid| *pid > 0);
        ServiceStatus {
            platform: self.platform,
            service_name: self.service_name.clone(),
            installed: values.get("LoadState").copied() == Some("loaded"),
            active: values.get("ActiveState").copied() == Some("active"),
            enabled: values.get("UnitFileState").copied() == Some("enabled"),
            pid,
            detail: values.get("ActiveState").map(|s| (*s).to_owned()),
            linger: self.linger_status(),
        }
    }

    fn status_launchd(&self) -> ServiceStatus {
        match self
            .runner
            .run("launchctl", &["print", &self.launchd_target()], false)
        {
            Ok(out) => {
                let pid = out
                    .stdout
                    .split_whitespace()
                    .position(|word| word == "pid")
                    .and_then(|idx| out.stdout.split_whitespace().nth(idx + 2))
                    .and_then(|v| v.trim_end_matches(';').parse::<i64>().ok())
                    .filter(|pid| *pid > 0);
                ServiceStatus {
                    platform: self.platform,
                    service_name: self.service_name.clone(),
                    installed: true,
                    active: pid.is_some(),
                    enabled: self.is_enabled_launchd(),
                    pid,
                    detail: Some(if pid.is_some() { "running" } else { "loaded" }.to_owned()),
                    linger: None,
                }
            }
            Err(_) => {
                let installed = self.definition_path.exists();
                ServiceStatus {
                    platform: self.platform,
                    service_name: self.service_name.clone(),
                    installed,
                    active: false,
                    enabled: installed && self.is_enabled_launchd(),
                    pid: None,
                    detail: None,
                    linger: None,
                }
            }
        }
    }

    pub fn logs(&self, follow: bool, lines: u32) -> anyhow::Result<()> {
        match self.platform {
            ServicePlatform::Systemd => {
                let lines_arg = lines.to_string();
                let mut args: Vec<&str> = vec![
                    "--user",
                    "--unit",
                    &self.service_name,
                    "--lines",
                    &lines_arg,
                ];
                if follow {
                    args.push("--follow");
                }
                self.run_inherit("journalctl", &args)
            }
            ServicePlatform::Launchd => {
                let lines_arg = lines.to_string();
                let stdout = self.stdout_path.display().to_string();
                let stderr = self.stderr_path.display().to_string();
                let mut args: Vec<&str> = vec!["-n", &lines_arg];
                if follow {
                    args.push("-F");
                }
                args.push(&stdout);
                args.push(&stderr);
                self.run_inherit("tail", &args)
            }
        }
    }

    /// Planned install argv (dry-run): the unconditional sequence
    /// `install` executes for the given flags. `daemon-reload` is
    /// listed first for systemd (it runs iff the definition changed).
    pub fn install_plan(
        &self,
        start_now: bool,
        start_on_login: bool,
        enable_linger: bool,
    ) -> Vec<Vec<String>> {
        let mut plan: Vec<Vec<String>> = Vec::new();
        match self.platform {
            ServicePlatform::Systemd => {
                plan.push(vec![
                    "systemctl".into(),
                    "--user".into(),
                    "daemon-reload".into(),
                ]);
                plan.push(vec![
                    "systemctl".into(),
                    "--user".into(),
                    (if start_on_login { "enable" } else { "disable" }).into(),
                    self.service_name.clone(),
                ]);
                if start_now {
                    plan.push(vec![
                        "systemctl".into(),
                        "--user".into(),
                        "start".into(),
                        self.service_name.clone(),
                    ]);
                }
                if enable_linger {
                    plan.push(vec![
                        "loginctl".into(),
                        "enable-linger".into(),
                        "<username>".into(),
                    ]);
                }
            }
            ServicePlatform::Launchd => {
                plan.push(vec![
                    "launchctl".into(),
                    "bootout".into(),
                    self.launchd_target(),
                ]);
                plan.push(vec![
                    "launchctl".into(),
                    (if start_on_login { "enable" } else { "disable" }).into(),
                    self.launchd_target(),
                ]);
                if start_on_login || start_now {
                    plan.push(vec![
                        "launchctl".into(),
                        "bootstrap".into(),
                        self.launchd_domain(),
                        self.definition_path.display().to_string(),
                    ]);
                }
                if !start_now {
                    plan.push(vec![
                        "launchctl".into(),
                        "bootout".into(),
                        self.launchd_target(),
                    ]);
                }
            }
        }
        plan
    }
}

/// Platform by OS string only (no supervisor probe).
pub fn platform_for_os(os: &str) -> Option<ServicePlatform> {
    match os {
        "macos" => Some(ServicePlatform::Launchd),
        "linux" => Some(ServicePlatform::Systemd),
        _ => None,
    }
}

/// Detection (upstream `:349`–`:361`): darwin -> launchd; linux
/// requires `systemctl --user show-environment` to succeed; anything
/// else unsupported. Err carries the loud reason.
pub fn detect_platform(os: &str, runner: &dyn CommandRunner) -> Result<ServicePlatform, String> {
    match platform_for_os(os) {
        Some(ServicePlatform::Launchd) => Ok(ServicePlatform::Launchd),
        Some(ServicePlatform::Systemd) => {
            match runner.run("systemctl", &["--user", "show-environment"], false) {
                Ok(_) => Ok(ServicePlatform::Systemd),
                Err(_) => Err(
                    "No usable systemd user manager was detected (common in containers and WSL1). Use paperclipai run instead."
                        .to_owned(),
                ),
            }
        }
        None => Err(format!(
            "Service management is not supported on {os}. Use paperclipai run instead."
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct FakeRunner {
        calls: RefCell<Vec<(String, Vec<String>, bool)>>,
        /// canned stdout keyed by program name
        stdout: Vec<(&'static str, &'static str)>,
        fail_programs: Vec<&'static str>,
    }

    impl FakeRunner {
        fn new() -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                stdout: Vec::new(),
                fail_programs: Vec::new(),
            }
        }
        fn argv(&self) -> Vec<Vec<String>> {
            self.calls
                .borrow()
                .iter()
                .map(|(program, args, _)| {
                    let mut row = vec![program.clone()];
                    row.extend(args.iter().cloned());
                    row
                })
                .collect()
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(
            &self,
            program: &str,
            args: &[&str],
            inherit: bool,
        ) -> Result<CommandOutput, String> {
            self.calls.borrow_mut().push((
                program.to_owned(),
                args.iter().map(|a| a.to_string()).collect(),
                inherit,
            ));
            if self.fail_programs.contains(&program) {
                return Err(format!("{program} failed (fake)"));
            }
            let stdout = self
                .stdout
                .iter()
                .find(|(name, _)| *name == program)
                .map(|(_, out)| out.to_string())
                .unwrap_or_default();
            Ok(CommandOutput {
                stdout,
                stderr: String::new(),
            })
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "paperclip-service-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn systemd_unit_is_byte_identical_to_upstream_template() {
        let unit = render_systemd_unit(
            "default",
            Path::new("/home/u/.local/bin/paperclipai"),
            Path::new("/home/u/.paperclip"),
        )
        .expect("render");
        let expected = "[Unit]\nDescription=Paperclip AI (default)\nAfter=network.target\nStartLimitIntervalSec=60\nStartLimitBurst=5\n\n[Service]\nType=notify\nNotifyAccess=all\nKillMode=mixed\nExecStart=\"/home/u/.local/bin/paperclipai\" run --instance \"default\"\nEnvironment=\"PAPERCLIP_SERVICE_MANAGED=1\"\nEnvironment=\"PAPERCLIP_INSTANCE_ID=default\"\nEnvironment=\"PAPERCLIP_HOME=/home/u/.paperclip\"\nWorkingDirectory=%h\nRestart=always\nRestartSec=5\nTimeoutStopSec=300\n\n[Install]\nWantedBy=default.target\n";
        assert_eq!(unit, expected);
    }

    #[test]
    fn launchd_plist_escapes_xml_and_matches_template() {
        let plist = render_launchd_plist(
            "inst-1",
            Path::new("/home/u/.local/bin/paperclipai"),
            Path::new("/home/u/.paperclip"),
            Path::new("/home/u/.paperclip/instances/inst-1/logs/service.log"),
            Path::new("/home/u/.paperclip/instances/inst-1/logs/service.err.log"),
        );
        assert!(plist.contains("<string>ing.paperclip.paperclipai.inst-1</string>"));
        assert!(plist.contains("<string>--instance</string><string>inst-1</string>"));
        assert!(plist.ends_with("</plist>\n"));
        // XML escaping matrix.
        assert_eq!(
            escape_xml("a&b<c>d\"e'f"),
            "a&amp;b&lt;c&gt;d&quot;e&apos;f"
        );
    }

    #[test]
    fn systemd_escaping_matrix_and_line_break_rejection() {
        assert_eq!(escape_systemd(r"C:\path\pen").unwrap(), r"C:\\path\\pen");
        assert_eq!(escape_systemd("50%$HOME").unwrap(), "50%%$$HOME");
        assert_eq!(escape_systemd("say \"hi\"").unwrap(), "say \\\"hi\\\"");
        assert!(escape_systemd("line\nbreak").is_err());
        assert!(escape_systemd("line\rbreak").is_err());
    }

    #[test]
    fn service_names_and_paths() {
        assert_eq!(systemd_service_name("default"), "paperclipai.service");
        assert_eq!(systemd_service_name("dev"), "paperclipai-dev.service");
        assert_eq!(launchd_service_name("default"), "ing.paperclip.paperclipai");
        assert_eq!(launchd_service_name("dev"), "ing.paperclip.paperclipai.dev");
        let runner = FakeRunner::new();
        let mgr = ServiceManager::new(
            ServicePlatform::Systemd,
            "dev",
            Path::new("/home/u"),
            Path::new("/home/u/.paperclip-rs"),
            PathBuf::from("/home/u/.local/bin/paperclipai"),
            &runner,
        );
        assert_eq!(
            mgr.definition_path,
            Path::new("/home/u/.config/systemd/user/paperclipai-dev.service")
        );
        let mgr = ServiceManager::new(
            ServicePlatform::Launchd,
            "dev",
            Path::new("/home/u"),
            Path::new("/home/u/.paperclip-rs"),
            PathBuf::from("/home/u/.local/bin/paperclipai"),
            &runner,
        );
        assert_eq!(
            mgr.definition_path,
            Path::new("/home/u/Library/LaunchAgents/ing.paperclip.paperclipai.dev.plist")
        );
    }

    #[test]
    fn instance_id_validation() {
        assert_eq!(validate_instance_id("default").unwrap(), "default");
        assert_eq!(validate_instance_id("a-1_B").unwrap(), "a-1_B");
        assert!(validate_instance_id("").is_err());
        assert!(validate_instance_id("a/b").is_err());
        assert!(validate_instance_id("a.b").is_err());
        assert!(validate_instance_id("a b").is_err());
    }

    #[test]
    fn write_if_changed_refuses_symlink_and_hardlink() {
        let dir = temp_dir("wic");
        let target = dir.join("real.service");
        std::fs::write(&target, "orig").expect("seed");
        let link = dir.join("link.service");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        #[cfg(unix)]
        {
            let err = write_if_changed(&link, "new").expect_err("symlink refused");
            assert!(err.to_string().contains("unsafe"), "{err}");
            // Hardlinked regular file refused.
            let hard = dir.join("hard.service");
            std::fs::hard_link(&target, &hard).expect("hardlink");
            let err = write_if_changed(&hard, "new").expect_err("hardlink refused");
            assert!(err.to_string().contains("unsafe"), "{err}");
        }
        // Changed / unchanged semantics on a fresh path.
        let fresh = dir.join("sub").join("paperclipai.service");
        assert!(write_if_changed(&fresh, "v1").expect("write v1"));
        assert!(!write_if_changed(&fresh, "v1").expect("unchanged"));
        assert!(write_if_changed(&fresh, "v2").expect("write v2"));
        assert_eq!(std::fs::read_to_string(&fresh).unwrap(), "v2");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_if_changed_refuses_symlinked_directory_without_chmod() {
        let dir = temp_dir("wicdir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let real = dir.join("real");
            std::fs::create_dir(&real).expect("real dir");
            std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755))
                .expect("seed mode");
            let linkdir = dir.join("linkdir");
            std::os::unix::fs::symlink(&real, &linkdir).expect("symlink dir");
            let path = linkdir.join("paperclipai.service");
            let err = write_if_changed(&path, "v1").expect_err("symlinked dir refused");
            assert!(err.to_string().contains("unsafe"), "{err}");
            let mode = std::fs::metadata(&real)
                .expect("target meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o755, "refusal precedes chmod: target untouched");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shim_ensure_and_marker_removal() {
        let dir = temp_dir("shim");
        let shim = dir.join("bin").join("paperclipai");
        let exe = Path::new("/opt/paperclip/paperclipai");
        assert!(ensure_shim(&shim, exe).expect("ensure creates"));
        let contents = std::fs::read_to_string(&shim).expect("read shim");
        assert!(is_managed_shim_contents(&contents), "managed: {contents}");
        assert!(contents.contains("exec '/opt/paperclip/paperclipai' \"$@\""));
        assert!(!ensure_shim(&shim, exe).expect("ensure idempotent"));
        // Non-managed file refused, never overwritten.
        let user_file = dir.join("user-paperclipai");
        std::fs::write(&user_file, "#!/bin/sh\necho mine\n").expect("seed user file");
        let err = ensure_shim(&user_file, exe).expect_err("non-managed refused");
        assert!(err.to_string().contains("non-managed"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&user_file).unwrap(),
            "#!/bin/sh\necho mine\n"
        );
        // Marker-verified removal only.
        assert!(!remove_managed_shim(&user_file));
        assert!(user_file.exists());
        assert!(remove_managed_shim(&shim));
        assert!(!shim.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn systemd_install_argv_sequence_with_fake_runner() {
        let dir = temp_dir("install");
        let user_home = dir.join("home");
        let runner = FakeRunner::new();
        let mgr = ServiceManager::new(
            ServicePlatform::Systemd,
            "default",
            &user_home,
            &dir.join("paperclip-rs"),
            dir.join(".local/bin/paperclipai"),
            &runner,
        );
        let changed = mgr.install(true, true).expect("install");
        assert!(changed);
        assert!(mgr.definition_path.exists());
        assert_eq!(
            runner.argv(),
            vec![
                vec!["systemctl", "--user", "daemon-reload"],
                vec!["systemctl", "--user", "enable", "paperclipai.service"],
                vec!["systemctl", "--user", "start", "paperclipai.service"],
            ]
        );
        // Second install: definition unchanged -> no daemon-reload.
        runner.calls.borrow_mut().clear();
        let changed = mgr.install(true, true).expect("reinstall");
        assert!(!changed);
        assert_eq!(
            runner.argv(),
            vec![
                vec!["systemctl", "--user", "enable", "paperclipai.service"],
                vec!["systemctl", "--user", "start", "paperclipai.service"],
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn systemd_status_parses_show_output() {
        let dir = temp_dir("status");
        let mut runner = FakeRunner::new();
        runner.stdout.push((
            "systemctl",
            "LoadState=loaded\nActiveState=active\nUnitFileState=enabled\nMainPID=4242\n",
        ));
        let mgr = ServiceManager::new(
            ServicePlatform::Systemd,
            "default",
            &dir,
            &dir,
            dir.join("paperclipai"),
            &runner,
        );
        let status = mgr.status();
        assert!(status.installed && status.active && status.enabled);
        assert_eq!(status.pid, Some(4242));
        assert_eq!(status.detail.as_deref(), Some("active"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detection_linux_requires_systemctl_probe() {
        let ok_runner = FakeRunner::new();
        assert_eq!(
            detect_platform("linux", &ok_runner).expect("linux ok"),
            ServicePlatform::Systemd
        );
        let mut fail_runner = FakeRunner::new();
        fail_runner.fail_programs.push("systemctl");
        let err = detect_platform("linux", &fail_runner).expect_err("linux refused");
        assert!(err.contains("No usable systemd"), "{err}");
        assert_eq!(
            detect_platform("macos", &fail_runner).expect("darwin ok"),
            ServicePlatform::Launchd
        );
        let err = detect_platform("windows", &ok_runner).expect_err("windows refused");
        assert!(err.contains("not supported on windows"), "{err}");
    }
}
