//! `paperclipai` CLI (`pc` argv0 persona): lifecycle commands
//! (`run`, `onboard`, `doctor`, `env`, `context`) and core client verbs over
//! the documented `/api` surface. See ARCHITECTURE.md "UI and CLI strategy"
//! and docs/plans/2026-12-09-modular-phases-plan.md §2.5.

mod client;
mod config;
mod mcp;

use anyhow::{Context as _, bail};
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use client::{Client, resolve_api_key, resolve_base};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[derive(Debug, Clone, Args)]
struct Global {
    /// Path to the instance config file.
    #[arg(short = 'c', long = "config", global = true, value_name = "PATH")]
    config: Option<PathBuf>,
    /// Instance data directory (default: $PAPERCLIP_HOME/instances/default).
    #[arg(short = 'd', long = "data-dir", global = true, value_name = "DIR")]
    data_dir: Option<PathBuf>,
    /// API base URL (overrides PAPERCLIP_API_URL and the context profile).
    #[arg(long = "api-base", global = true, value_name = "URL")]
    api_base: Option<String>,
    /// Bearer API key (overrides PAPERCLIP_API_KEY). Prefer setting the
    /// PAPERCLIP_API_KEY environment variable instead of passing this flag:
    /// a flag value is visible in the process list and shell history.
    #[arg(long = "api-key", global = true, value_name = "KEY")]
    api_key: Option<String>,
    /// Heartbeat run id, sent as the `x-paperclip-run-id` header.
    #[arg(long = "run-id", global = true, value_name = "ID")]
    run_id: Option<String>,
    /// Emit machine-readable JSON output.
    #[arg(long = "json", global = true)]
    json: bool,
    /// Company id for company-scoped commands.
    #[arg(short = 'C', long = "company-id", global = true, value_name = "ID")]
    company_id: Option<String>,
}

#[derive(Debug, Parser)]
#[command(name = "paperclipai", about = "Paperclip control-plane CLI", version)]
struct Cli {
    #[command(flatten)]
    global: Global,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the Paperclip server in the foreground.
    Run {
        /// Bind address/host for the server.
        #[arg(long)]
        bind: Option<String>,
        /// Port for the server.
        #[arg(long)]
        port: Option<u16>,
        /// Skip the pre-flight doctor checks.
        #[arg(long)]
        force: bool,
    },
    /// Quickstart onboarding: write default instance config and secrets.
    Onboard {
        /// Accept defaults without prompting and write files.
        #[arg(short = 'y', long = "yes")]
        yes: bool,
        /// Bind address/host to write into the default config.
        #[arg(long)]
        bind: Option<String>,
    },
    /// Check config, port availability and home writability.
    Doctor,
    /// Print the effective environment with the source of each value.
    Env,
    /// Show or list saved connection context profiles.
    Context {
        #[command(subcommand)]
        action: ContextAction,
    },
    /// Companies.
    Company {
        #[command(subcommand)]
        action: CompanyAction,
    },
    /// Agents.
    Agent {
        #[command(subcommand)]
        action: AgentAction,
    },
    /// Issues.
    Issue {
        #[command(subcommand)]
        action: IssueAction,
    },
    /// Goals.
    Goal {
        #[command(subcommand)]
        action: GoalAction,
    },
    /// Projects.
    Project {
        #[command(subcommand)]
        action: ProjectAction,
    },
    /// Approvals.
    Approval {
        #[command(subcommand)]
        action: ApprovalAction,
    },
    /// Run the MCP server over stdio (tools forward to the REST API).
    Mcp,
    /// Wake an agent (POST /api/agents/{id}/wakeup).
    Wake {
        /// Agent id.
        #[arg(value_name = "ID")]
        agent_id: String,
    },
}

#[derive(Debug, Clone, Subcommand)]
enum ContextAction {
    /// Show the effective context profile.
    Show,
    /// List saved context profile names.
    List,
}

#[derive(Debug, Subcommand)]
enum CompanyAction {
    /// List companies (GET /api/companies).
    List,
    /// Get one company (GET /api/companies/{id}).
    Get {
        #[arg(value_name = "ID")]
        id: String,
    },
    /// Create a company (POST /api/companies).
    Create {
        name: String,
        /// Unique company prefix (e.g. PAP).
        #[arg(long)]
        prefix: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum AgentAction {
    /// List agents in a company (GET /api/companies/{cid}/agents).
    List {
        /// Company id (overrides -C/--company-id).
        #[arg(long = "company", value_name = "ID")]
        company: Option<String>,
    },
    /// Get one agent (GET /api/agents/{id}).
    Get {
        #[arg(value_name = "ID")]
        id: String,
    },
}

#[derive(Debug, Subcommand)]
enum IssueAction {
    /// List issues in a company (GET /api/companies/{cid}/issues).
    List {
        /// Company id (overrides -C/--company-id).
        #[arg(long = "company", value_name = "ID")]
        company: Option<String>,
    },
    /// Get one issue by id or identifier, e.g. PAP-12 (GET /api/issues/{ref}).
    Get {
        #[arg(value_name = "REF")]
        ref_: String,
    },
    /// Create an issue (POST /api/companies/{cid}/issues).
    Create {
        /// Company id (overrides -C/--company-id).
        #[arg(long = "company", value_name = "ID")]
        company: Option<String>,
        title: String,
        /// Assignee agent id.
        #[arg(long = "assignee-agent", value_name = "ID")]
        assignee_agent: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum GoalAction {
    /// List goals in a company (GET /api/companies/{cid}/goals).
    List {
        /// Company id (overrides -C/--company-id).
        #[arg(long = "company", value_name = "ID")]
        company: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum ProjectAction {
    /// List projects in a company (GET /api/companies/{cid}/projects).
    List {
        /// Company id (overrides -C/--company-id).
        #[arg(long = "company", value_name = "ID")]
        company: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum ApprovalAction {
    /// List approvals in a company (GET /api/companies/{cid}/approvals).
    List {
        /// Company id (overrides -C/--company-id).
        #[arg(long = "company", value_name = "ID")]
        company: Option<String>,
    },
}

/// Pre-pass: load the instance `.env` (no-override) before CLI parsing so
/// env-backed settings honour it. Scans argv for `-d/--data-dir`/`-c`.
fn preload_dotenv() {
    let mut instance: Option<PathBuf> = None;
    let mut args = std::env::args().skip(1).peekable();
    while let Some(arg) = args.next() {
        if arg == "-d" || arg == "--data-dir" {
            if let Some(value) = args.next() {
                instance = Some(PathBuf::from(value));
            }
        } else if let Some(value) = arg.strip_prefix("--data-dir=") {
            instance = Some(PathBuf::from(value));
        } else if arg == "-c" || arg == "--config" {
            if let Some(value) = args.next()
                && let Some(parent) = Path::new(&value).parent()
            {
                instance = Some(parent.to_path_buf());
            }
        } else if let Some(value) = arg.strip_prefix("--config=")
            && let Some(parent) = Path::new(value).parent()
        {
            instance = Some(parent.to_path_buf());
        }
    }
    let instance = instance.unwrap_or_else(|| config::instance_dir(None));
    config::load_instance_dotenv(&instance);
}

fn build_client(global: &Global) -> anyhow::Result<Client> {
    let home = config::home_dir();
    let profile = config::read_context_profile(&home);
    let env_url = std::env::var("PAPERCLIP_API_URL").ok();
    let base = resolve_base(
        global.api_base.as_deref(),
        env_url.as_deref(),
        profile.as_ref().and_then(|p| p.api_base.as_deref()),
    );
    let env_key = std::env::var("PAPERCLIP_API_KEY").ok();
    let api_key = resolve_api_key(
        global.api_key.as_deref(),
        env_key.as_deref().or_else(|| {
            if global.api_key.is_none() {
                profile.as_ref().and_then(|p| p.api_key.as_deref())
            } else {
                None
            }
        }),
    );
    Client::new(base, api_key, global.run_id.clone()).map_err(anyhow::Error::from)
}

fn resolve_company(global: &Global, sub_company: Option<String>) -> anyhow::Result<String> {
    if let Some(company) = sub_company.filter(|s| !s.trim().is_empty()) {
        return Ok(company);
    }
    if let Some(company) = global.company_id.clone().filter(|s| !s.trim().is_empty()) {
        return Ok(company);
    }
    let home = config::home_dir();
    if let Some(company) = config::read_context_profile(&home)
        .and_then(|p| p.company_id)
        .filter(|s| !s.trim().is_empty())
    {
        return Ok(company);
    }
    bail!("a company id is required: pass -C/--company-id (or --company on this command)")
}

fn print_value(value: &Value) {
    match serde_json::to_string_pretty(value) {
        Ok(text) => println!("{text}"),
        Err(_) => println!("{value}"),
    }
}

struct Check {
    ok: bool,
    label: String,
}

fn doctor_checks(global: &Global) -> Vec<Check> {
    let home = config::home_dir();
    let instance = config::instance_dir(global.data_dir.as_deref());
    let cfg_path = config::config_path(global.config.as_deref(), &instance);
    let mut checks = Vec::new();

    let config_value = match config::read_config_file(&cfg_path) {
        Ok(Some(value)) => {
            checks.push(Check {
                ok: true,
                label: format!("config {} exists and parses", cfg_path.display()),
            });
            Some(value)
        }
        Ok(None) => {
            checks.push(Check {
                ok: false,
                label: format!(
                    "config {} is missing — run `paperclipai onboard -y` to create defaults",
                    cfg_path.display()
                ),
            });
            None
        }
        Err(e) => {
            checks.push(Check {
                ok: false,
                label: format!("config {} does not parse: {e:#}", cfg_path.display()),
            });
            None
        }
    };

    let port = config::config_port(config_value.as_ref()).unwrap_or(3100);
    let host = config::normalize_bind(
        &config::config_bind(config_value.as_ref()).unwrap_or_else(|| "loopback".into()),
    );
    match std::net::TcpListener::bind((host.as_str(), port)) {
        Ok(_) => checks.push(Check {
            ok: true,
            label: format!("port {port} on {host} is free"),
        }),
        Err(e) => checks.push(Check {
            ok: false,
            label: format!("port {port} on {host} is not free: {e}"),
        }),
    }

    if !home.is_dir() {
        checks.push(Check {
            ok: false,
            label: format!(
                "home {} does not exist — run `paperclipai onboard -y`",
                home.display()
            ),
        });
    } else {
        let probe = home.join(format!(".paperclip-doctor-probe-{}", std::process::id()));
        match std::fs::write(&probe, b"ok").and_then(|()| std::fs::remove_file(&probe)) {
            Ok(()) => checks.push(Check {
                ok: true,
                label: format!("home {} is writable", home.display()),
            }),
            Err(e) => checks.push(Check {
                ok: false,
                label: format!("home {} is not writable: {e}", home.display()),
            }),
        }
    }
    checks
}

fn cmd_doctor(global: &Global) -> i32 {
    let checks = doctor_checks(global);
    let mut failed = false;
    for check in &checks {
        if check.ok {
            println!("PASS: {}", check.label);
        } else {
            println!("FAIL: {}", check.label);
            failed = true;
        }
    }
    if failed { 1 } else { 0 }
}

/// True for env names whose values must never be printed (`*_SECRET`/`*_KEY`).
fn is_secret_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper == "SECRET" || upper == "KEY" || upper.ends_with("_SECRET") || upper.ends_with("_KEY")
}

/// Mask the password in a URL's userinfo, keeping scheme, user, host and path.
fn redact_database_url(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        return url.to_owned();
    };
    let (scheme, rest) = url.split_at(scheme_end + 3);
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(authority_end);
    let Some(at) = authority.rfind('@') else {
        return url.to_owned();
    };
    let (userinfo, host) = authority.split_at(at);
    let Some(colon) = userinfo.find(':') else {
        return url.to_owned();
    };
    format!("{}{}:***{}{}", scheme, &userinfo[..colon], host, tail)
}

/// Redact a value for `env` output: DATABASE_URL passwords are masked and
/// `*_SECRET`/`*_KEY` values are fully redacted.
fn redact_env_value(name: &str, value: &str) -> String {
    if name.eq_ignore_ascii_case("DATABASE_URL") {
        redact_database_url(value)
    } else if is_secret_env_name(name) {
        "***".to_owned()
    } else {
        value.to_owned()
    }
}

fn cmd_env(global: &Global) -> anyhow::Result<i32> {
    let instance = config::instance_dir(global.data_dir.as_deref());
    let cfg_path = config::config_path(global.config.as_deref(), &instance);
    // A missing/unparseable config must not crash `env`; defaults apply.
    let config_value = config::read_config_file(&cfg_path)
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({}));

    let (port, port_source) = match std::env::var("PORT") {
        Ok(v) if !v.trim().is_empty() => (v, "env"),
        _ => match config::config_port(Some(&config_value)) {
            Some(p) => (p.to_string(), "config"),
            None => ("3100".to_owned(), "default"),
        },
    };
    let (host, host_source) =
        match std::env::var("HOST").or_else(|_| std::env::var("PAPERCLIP_BIND")) {
            Ok(v) if !v.trim().is_empty() => (v, "env"),
            _ => match config::config_bind(Some(&config_value)) {
                Some(b) => (config::normalize_bind(&b), "config"),
                None => ("127.0.0.1".to_owned(), "default"),
            },
        };
    let (database_url, db_source) = match std::env::var("DATABASE_URL") {
        Ok(v) if !v.trim().is_empty() => (v, "env"),
        _ => (
            format!("sqlite://{}", instance.join("paperclip.db").display()),
            "default",
        ),
    };
    let home = config::home_dir();
    let home_source = if std::env::var("PAPERCLIP_HOME").is_ok_and(|v| !v.trim().is_empty()) {
        "env"
    } else {
        "default"
    };

    println!("PORT={port} (source: {port_source})");
    println!("HOST={host} (source: {host_source})");
    println!(
        "DATABASE_URL={} (source: {db_source})",
        redact_env_value("DATABASE_URL", &database_url)
    );
    println!("PAPERCLIP_HOME={} (source: {home_source})", home.display());
    // Surface any *_SECRET/*_KEY variables present in the environment, but
    // never their values.
    let mut secret_names: Vec<String> = std::env::vars()
        .map(|(name, _)| name)
        .filter(|name| is_secret_env_name(name))
        .collect();
    secret_names.sort();
    secret_names.dedup();
    for name in secret_names {
        println!("{name}=*** (source: env)");
    }
    Ok(0)
}

fn cmd_onboard(global: &Global, yes: bool, bind: Option<String>) -> anyhow::Result<i32> {
    let home = config::home_dir();
    let instance = config::instance_dir(global.data_dir.as_deref());
    if !yes {
        let defaults = config::quickstart_config(bind.as_deref());
        println!("Dry run — nothing will be written.");
        println!("Instance directory: {}", instance.display());
        println!("Default config.json would be:");
        println!("{}", serde_json::to_string_pretty(&defaults)?);
        println!("Plus .env and secrets/master.key (0600, random 32 bytes, base64).");
        println!("Re-run with -y to apply: `paperclipai onboard -y`");
        return Ok(0);
    }
    let lines = config::write_onboard_files(&home, &instance, bind.as_deref())?;
    for line in lines {
        println!("{line}");
    }
    println!("Next step: `paperclipai run`");
    Ok(0)
}

fn resolve_server_binary() -> anyhow::Result<PathBuf> {
    if let Ok(value) = std::env::var("PAPERCLIP_SERVER_BIN")
        && !value.trim().is_empty()
    {
        return Ok(PathBuf::from(value));
    }
    let sibling = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|d| d.join("paperclip-server")));
    if let Some(path) = &sibling
        && path.is_file()
    {
        return Ok(path.clone());
    }
    let sibling_desc = sibling
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "<unknown exe dir>/paperclip-server".to_owned());
    bail!(
        "paperclip-server binary not found: neither $PAPERCLIP_SERVER_BIN nor sibling {sibling_desc} exists; \
         build it with `cargo build -p paperclip-server` next to this binary, run `cargo run -p paperclip-server`, \
         or set PAPERCLIP_SERVER_BIN to the server binary"
    )
}

async fn cmd_run(
    global: &Global,
    bind: Option<String>,
    port: Option<u16>,
    force: bool,
) -> anyhow::Result<i32> {
    let home = config::home_dir();
    let instance = config::instance_dir(global.data_dir.as_deref());
    let cfg_path = config::config_path(global.config.as_deref(), &instance);
    let config_value = config::read_config_file(&cfg_path).ok().flatten();

    if !force {
        let failed: Vec<String> = doctor_checks(global)
            .into_iter()
            .filter(|c| !c.ok)
            .map(|c| c.label)
            .collect();
        if !failed.is_empty() {
            bail!(
                "doctor checks failed (pass --force to run anyway): {}",
                failed.join("; ")
            );
        }
    }

    let server_port = port
        .or_else(|| config::config_port(config_value.as_ref()))
        .unwrap_or(3100);
    let server_host = config::normalize_bind(
        &bind
            .clone()
            .or_else(|| config::config_bind(config_value.as_ref()))
            .unwrap_or_else(|| "loopback".to_owned()),
    );

    let server_bin = resolve_server_binary()?;
    std::fs::create_dir_all(&instance)
        .with_context(|| format!("cannot create instance dir {}", instance.display()))?;

    let mut command = tokio::process::Command::new(&server_bin);
    command
        .env("PORT", server_port.to_string())
        .env("HOST", &server_host)
        .env("PAPERCLIP_HOME", &home);
    let mut child = command
        .spawn()
        .with_context(|| format!("cannot spawn server {}", server_bin.display()))?;
    let pid = child.id().unwrap_or(0);

    let runtime_info = instance.join("runtime-info.json");
    let info = json!({"pid": pid, "port": server_port});
    if let Ok(text) = serde_json::to_string_pretty(&info) {
        let _ = std::fs::write(&runtime_info, format!("{text}\n"));
    }

    let status = wait_forwarding_signals(&mut child).await;
    let _ = std::fs::remove_file(&runtime_info);
    Ok(match status.code() {
        Some(code) => code,
        #[cfg(unix)]
        None => {
            use std::os::unix::process::ExitStatusExt as _;
            status.signal().map(|s| 128 + s).unwrap_or(1)
        }
        #[cfg(not(unix))]
        None => 1,
    })
}

async fn wait_forwarding_signals(child: &mut tokio::process::Child) -> std::process::ExitStatus {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigint = signal(SignalKind::interrupt()).ok();
        let mut sigterm = signal(SignalKind::terminate()).ok();
        let mut forwarded = false;
        loop {
            tokio::select! {
                status = child.wait() => return status.expect("waiting for server child failed"),
                _ = async { match sigint.as_mut() { Some(s) => s.recv().await, None => std::future::pending::<Option<()>>().await } }, if !forwarded => {
                    forwarded = true;
                    forward_signal(child, libc::SIGINT);
                }
                _ = async { match sigterm.as_mut() { Some(s) => s.recv().await, None => std::future::pending::<Option<()>>().await } }, if !forwarded => {
                    forwarded = true;
                    forward_signal(child, libc::SIGTERM);
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let mut forwarded = false;
        loop {
            tokio::select! {
                status = child.wait() => return status.expect("waiting for server child failed"),
                _ = tokio::signal::ctrl_c(), if !forwarded => {
                    forwarded = true;
                    let _ = child.kill().await;
                }
            }
        }
    }
}

#[cfg(unix)]
fn forward_signal(child: &tokio::process::Child, sig: libc::c_int) {
    if let Some(pid) = child.id() {
        // SAFETY: pid is our live child pid obtained from the OS handle.
        unsafe {
            libc::kill(pid as libc::pid_t, sig);
        }
    }
}

async fn cmd_context(global: &Global, action: ContextAction) -> anyhow::Result<i32> {
    let home = config::home_dir();
    match action {
        ContextAction::Show => {
            if let Some(value) = config::read_context_value(&home) {
                print_value(&value);
            } else {
                let client = build_client(global)?;
                print_value(&json!({
                    "profile": "default",
                    "apiBase": client.base(),
                    "source": "default (no context.json found)",
                }));
            }
            Ok(0)
        }
        ContextAction::List => {
            let names = config::list_context_profiles(&home);
            if names.is_empty() {
                println!("default");
            } else {
                for name in names {
                    println!("{name}");
                }
            }
            Ok(0)
        }
    }
}

async fn cmd_client(global: &Global, command: &Command) -> anyhow::Result<i32> {
    let client = build_client(global)?;
    match command {
        Command::Company { action } => match action {
            CompanyAction::List => print_value(&client.get("/api/companies").await?),
            CompanyAction::Get { id } => {
                print_value(&client.get(&format!("/api/companies/{id}")).await?)
            }
            CompanyAction::Create { name, prefix } => {
                let mut body = json!({"name": name});
                if let Some(prefix) = prefix {
                    body["prefix"] = json!(prefix);
                }
                print_value(&client.post_json("/api/companies", body).await?)
            }
        },
        Command::Agent { action } => match action {
            AgentAction::List { company } => {
                let cid = resolve_company(global, company.clone())?;
                print_value(&client.get(&format!("/api/companies/{cid}/agents")).await?)
            }
            AgentAction::Get { id } => {
                print_value(&client.get(&format!("/api/agents/{id}")).await?)
            }
        },
        Command::Issue { action } => match action {
            IssueAction::List { company } => {
                let cid = resolve_company(global, company.clone())?;
                print_value(&client.get(&format!("/api/companies/{cid}/issues")).await?)
            }
            IssueAction::Get { ref_ } => {
                print_value(&client.get(&format!("/api/issues/{ref_}")).await?)
            }
            IssueAction::Create {
                company,
                title,
                assignee_agent,
            } => {
                let cid = resolve_company(global, company.clone())?;
                let mut body = json!({"title": title});
                if let Some(agent) = assignee_agent {
                    body["assigneeAgentId"] = json!(agent);
                }
                print_value(
                    &client
                        .post_json(&format!("/api/companies/{cid}/issues"), body)
                        .await?,
                )
            }
        },
        Command::Goal { action } => match action {
            GoalAction::List { company } => {
                let cid = resolve_company(global, company.clone())?;
                print_value(&client.get(&format!("/api/companies/{cid}/goals")).await?)
            }
        },
        Command::Project { action } => match action {
            ProjectAction::List { company } => {
                let cid = resolve_company(global, company.clone())?;
                print_value(
                    &client
                        .get(&format!("/api/companies/{cid}/projects"))
                        .await?,
                )
            }
        },
        Command::Approval { action } => match action {
            ApprovalAction::List { company } => {
                let cid = resolve_company(global, company.clone())?;
                print_value(
                    &client
                        .get(&format!("/api/companies/{cid}/approvals"))
                        .await?,
                )
            }
        },
        Command::Wake { agent_id } => print_value(
            &client
                .post_json(&format!("/api/agents/{agent_id}/wakeup"), json!({}))
                .await?,
        ),
        _ => bail!("internal error: non-client command reached the client dispatcher"),
    }
    Ok(0)
}

/// `paperclipai mcp`: stdio MCP server (Phase 4 contract section 4).
///
/// Unlike `build_client`, a missing base URL or API key is a hard error
/// here (contract 4.4): an MCP host launches this with explicit env, and
/// silently talking to the loopback default would mask misconfiguration.
/// The run id falls back to `PAPERCLIP_RUN_ID`; the default company is
/// `resolve_company` when resolvable, else `PAPERCLIP_COMPANY_ID`.
/// Never routes through `print_value`: stdout is protocol-only.
async fn cmd_mcp(global: &Global) -> anyhow::Result<i32> {
    let home = config::home_dir();
    let profile = config::read_context_profile(&home);
    let env_url = std::env::var("PAPERCLIP_API_URL").ok();
    let profile_base = profile.as_ref().and_then(|p| p.api_base.as_deref());
    let has_explicit_base = global
        .api_base
        .as_deref()
        .is_some_and(|v| !v.trim().is_empty())
        || env_url.as_deref().is_some_and(|v| !v.trim().is_empty())
        || profile_base.is_some_and(|v| !v.trim().is_empty());
    if !has_explicit_base {
        bail!("MCP server needs an API base URL: set PAPERCLIP_API_URL or pass --api-base");
    }
    let base = resolve_base(global.api_base.as_deref(), env_url.as_deref(), profile_base);
    let env_key = std::env::var("PAPERCLIP_API_KEY").ok();
    let api_key = resolve_api_key(
        global.api_key.as_deref(),
        env_key.as_deref().or_else(|| {
            if global.api_key.is_none() {
                profile.as_ref().and_then(|p| p.api_key.as_deref())
            } else {
                None
            }
        }),
    );
    let Some(api_key) = api_key else {
        bail!("MCP server needs an API key: set PAPERCLIP_API_KEY or pass --api-key");
    };
    let run_id = global
        .run_id
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("PAPERCLIP_RUN_ID")
                .ok()
                .filter(|s| !s.trim().is_empty())
        });
    let client = Client::new(base, Some(api_key), run_id)?;
    let default_company = resolve_company(global, None).ok().or_else(|| {
        std::env::var("PAPERCLIP_COMPANY_ID")
            .ok()
            .filter(|s| !s.trim().is_empty())
    });
    let agent_id = std::env::var("PAPERCLIP_AGENT_ID")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let server = mcp::PaperclipMcpServer::new(client, default_company, agent_id);
    mcp::run_mcp(server).await
}

async fn dispatch(cli: Cli) -> anyhow::Result<i32> {
    let global = cli.global;
    match &cli.command {
        Command::Run { bind, port, force } => cmd_run(&global, bind.clone(), *port, *force).await,
        Command::Onboard { yes, bind } => cmd_onboard(&global, *yes, bind.clone()),
        Command::Doctor => Ok(cmd_doctor(&global)),
        Command::Env => cmd_env(&global),
        Command::Context { action } => cmd_context(&global, action.clone()).await,
        Command::Mcp => cmd_mcp(&global).await,
        _ => cmd_client(&global, &cli.command).await,
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    preload_dotenv();
    let argv0 = std::env::args()
        .next()
        .unwrap_or_else(|| "paperclipai".to_owned());
    let prog = if Path::new(&argv0)
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| n == "pc" || n == "pc.exe")
        .unwrap_or(false)
    {
        "pc"
    } else {
        "paperclipai"
    };
    let matches = Cli::command().bin_name(prog).get_matches();
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    match dispatch(cli).await {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn database_url_password_is_masked_keeping_host_and_db() {
        assert_eq!(
            redact_database_url("postgres://user:s3cret@db.example.com:5432/paperclip"),
            "postgres://user:***@db.example.com:5432/paperclip"
        );
        assert_eq!(
            redact_database_url("postgres://user@db.example.com/paperclip"),
            "postgres://user@db.example.com/paperclip"
        );
        assert_eq!(
            redact_database_url("sqlite:///tmp/paperclip.db"),
            "sqlite:///tmp/paperclip.db"
        );
    }

    #[test]
    fn secret_and_key_env_values_are_fully_redacted() {
        assert_eq!(redact_env_value("APP_SECRET", "s3cret"), "***");
        assert_eq!(redact_env_value("PAPERCLIP_API_KEY", "s3cret"), "***");
        assert_eq!(redact_env_value("PORT", "3100"), "3100");
        assert!(is_secret_env_name("MY_SECRET"));
        assert!(is_secret_env_name("MY_KEY"));
        assert!(!is_secret_env_name("PORT"));
    }
}
