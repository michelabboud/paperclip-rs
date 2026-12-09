//! Integration tests driving the real `paperclipai` binary as a subprocess.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_paperclipai"))
}

fn temp_home(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "paperclip-cli-test-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp home");
    dir
}

fn run(home: &Path, args: &[&str]) -> Output {
    run_bin(&bin_path(), home, args)
}

fn run_bin(bin: &Path, home: &Path, args: &[&str]) -> Output {
    Command::new(bin)
        .args(args)
        .env("PAPERCLIP_HOME", home)
        .env("HOME", home)
        .env_remove("PAPERCLIP_API_URL")
        .env_remove("PAPERCLIP_API_KEY")
        .env_remove("PAPERCLIP_SERVER_BIN")
        .env_remove("PAPERCLIP_CONFIG")
        .env_remove("PORT")
        .env_remove("HOST")
        .env_remove("DATABASE_URL")
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|e| panic!("failed to run {}: {e}", bin.display()))
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn onboard_yes_writes_config_env_and_secret_key() {
    let home = temp_home("onboard-yes");
    let out = run(&home, &["onboard", "-y"]);
    assert!(
        out.status.success(),
        "onboard -y failed: {}{}",
        stdout(&out),
        stderr(&out)
    );
    assert!(
        stdout(&out).contains("paperclipai run"),
        "next step missing: {}",
        stdout(&out)
    );

    let instance = home.join("instances").join("default");
    let config_text =
        std::fs::read_to_string(instance.join("config.json")).expect("config.json written");
    let config: serde_json::Value = serde_json::from_str(&config_text).expect("config.json parses");
    assert_eq!(config["server"]["port"], 3100);
    assert_eq!(config["server"]["bind"], "loopback");
    // Full upstream-shaped config (Phase 9 flip): never writes the
    // invalid `database.mode: "sqlite"` claim.
    assert!(
        config["database"].get("mode").is_none(),
        "sqlite mode must not be written: {config}"
    );
    assert_eq!(config["$meta"]["version"], 1);
    assert_eq!(config["$meta"]["source"], "onboard");
    assert_eq!(config["secrets"]["provider"], "local_encrypted");

    let dotenv = std::fs::read_to_string(instance.join(".env")).expect(".env written");
    assert!(dotenv.contains("PORT=3100"), ".env lacks PORT: {dotenv}");
    for key in [
        "PAPERCLIP_AGENT_JWT_SECRET",
        "PAPERCLIP_TOOL_ACTION_SIGNING_SECRET",
    ] {
        let value = dotenv
            .lines()
            .find_map(|line| line.strip_prefix(&format!("{key}=")))
            .unwrap_or_else(|| panic!(".env lacks {key}: {dotenv}"));
        assert_eq!(value.len(), 64, "{key} must be 32-byte hex: {value}");
        assert!(
            value.chars().all(|c| c.is_ascii_hexdigit()),
            "{key} hex: {value}"
        );
    }

    let key_path = instance.join("secrets").join("master.key");
    assert!(key_path.is_file(), "master.key written");
    let key_text = std::fs::read_to_string(&key_path).expect("master.key readable");
    assert!(!key_text.trim().is_empty(), "master.key non-empty");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&key_path)
            .expect("master.key metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "master.key must be mode 0600, got {mode:o}");
        let env_mode = std::fs::metadata(instance.join(".env"))
            .expect(".env metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(env_mode, 0o600, ".env must be mode 0600, got {env_mode:o}");
    }
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn onboard_without_yes_is_dry_run_and_writes_nothing() {
    let home = temp_home("onboard-dry");
    let out = run(&home, &["onboard"]);
    assert!(
        out.status.success(),
        "dry-run onboard failed: {}",
        stderr(&out)
    );
    let text = stdout(&out);
    assert!(
        text.contains("-y"),
        "dry run must say re-run with -y: {text}"
    );
    assert!(
        !home
            .join("instances")
            .join("default")
            .join("config.json")
            .exists(),
        "dry run must not write config"
    );
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn env_command_mentions_paperclip_home() {
    let home = temp_home("env");
    let out = run(&home, &["env"]);
    assert!(out.status.success(), "env failed: {}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("PAPERCLIP_HOME="), "env output: {text}");
    assert!(
        text.contains(&home.display().to_string()),
        "env output: {text}"
    );
    assert!(text.contains("PORT="), "env output: {text}");
    assert!(text.contains("HOST="), "env output: {text}");
    assert!(text.contains("DATABASE_URL="), "env output: {text}");
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn doctor_fails_cleanly_on_empty_home() {
    let home = temp_home("doctor-empty");
    let out = run(&home, &["doctor"]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "doctor on empty home must exit 1; stdout={} stderr={}",
        stdout(&out),
        stderr(&out)
    );
    let text = stdout(&out);
    assert!(text.contains("FAIL:"), "doctor output: {text}");
    assert!(
        text.contains("onboard -y"),
        "doctor must hint at onboard -y: {text}"
    );
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn doctor_passes_after_onboard() {
    let home = temp_home("doctor-ok");
    let onboard = run(&home, &["onboard", "-y"]);
    assert!(onboard.status.success(), "onboard: {}", stderr(&onboard));
    let out = run(&home, &["doctor"]);
    assert!(
        out.status.success(),
        "doctor after onboard must pass: {}{}",
        stdout(&out),
        stderr(&out)
    );
    assert!(
        stdout(&out).contains("PASS:"),
        "doctor output: {}",
        stdout(&out)
    );
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn help_lists_subcommands() {
    let home = temp_home("help");
    let out = run(&home, &["--help"]);
    assert!(out.status.success(), "--help failed: {}", stderr(&out));
    let text = stdout(&out);
    for name in [
        "run", "onboard", "doctor", "env", "context", "company", "agent", "issue", "goal",
        "project", "approval", "wake", "mcp",
    ] {
        assert!(text.contains(name), "--help must list {name}: {text}");
    }
    let _ = std::fs::remove_dir_all(&home);
}

#[cfg(unix)]
#[test]
fn pc_persona_uses_pc_as_program_name() {
    let home = temp_home("pc-persona");
    let pc_bin = home.join("pc");
    std::fs::copy(bin_path(), &pc_bin).expect("copy binary as pc");
    use std::os::unix::fs::PermissionsExt as _;
    let mut perms = std::fs::metadata(&pc_bin)
        .expect("pc metadata")
        .permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&pc_bin, perms).expect("chmod pc");

    let out = run_bin(&pc_bin, &home, &["--help"]);
    assert!(out.status.success(), "pc --help failed: {}", stderr(&out));
    let text = stdout(&out);
    assert!(
        text.contains("Usage: pc"),
        "pc persona must show `Usage: pc`: {text}"
    );
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn service_install_dry_run_prints_definition_and_writes_nothing() {
    let home = temp_home("service-dry-run");
    let out = run(&home, &["service", "install", "--dry-run"]);
    assert!(
        out.status.success(),
        "service install --dry-run failed: {}{}",
        stdout(&out),
        stderr(&out)
    );
    let text = stdout(&out);
    let parsed: serde_json::Value =
        serde_json::from_str(&text).expect("dry-run prints a JSON envelope");
    assert_eq!(parsed["dryRun"], true);
    let definition = parsed["definition"].as_str().expect("definition printed");
    let definition_path = parsed["definitionPath"].as_str().expect("definitionPath");
    assert!(!definition_path.trim().is_empty());
    // Golden unit/plist body (byte-identical templates, unit-tested
    // in service.rs; here assert the ExecStart wiring end to end).
    assert!(
        definition.contains("run --instance"),
        "definition must wire `run --instance`: {definition}"
    );
    assert!(
        parsed["plannedArgv"]
            .as_array()
            .is_some_and(|a| !a.is_empty()),
        "planned argv printed: {text}"
    );
    // Writes nothing: no service definition dir, no shim.
    assert!(
        !home.join(".config").join("systemd").exists(),
        "dry-run must not create systemd dir"
    );
    assert!(
        !home.join(".local").join("bin").join("paperclipai").exists(),
        "dry-run must not write the shim"
    );
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn update_without_manifest_is_loud_and_install_refuses() {
    let home = temp_home("update-none");
    let out = run(&home, &["update", "--check"]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "update --check exit: {}{}",
        stdout(&out),
        stderr(&out)
    );
    assert!(
        stdout(&out).contains("no managed install recorded"),
        "loud envelope: {}",
        stdout(&out)
    );
    let out = run(&home, &["install"]);
    assert!(!out.status.success(), "install must refuse loud");
    assert!(
        stderr(&out).contains("no managed install recorded"),
        "install refusal: {}",
        stderr(&out)
    );
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn onboard_refuses_invalid_existing_config() {
    let home = temp_home("onboard-invalid");
    let instance = home.join("instances").join("default");
    std::fs::create_dir_all(&instance).expect("instance dir");
    std::fs::write(
        instance.join("config.json"),
        "{\"database\": {\"mode\": \"sqlite\"}}\n",
    )
    .expect("seed invalid config");
    let out = run(&home, &["onboard", "-y"]);
    assert!(!out.status.success(), "onboard must refuse invalid config");
    assert!(
        stderr(&out).contains("unsupported database.mode"),
        "loud sqlite refusal: {}",
        stderr(&out)
    );
    let _ = std::fs::remove_dir_all(&home);
}
