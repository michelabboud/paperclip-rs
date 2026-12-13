//! `paperclip-server` binary: tracing → config → connect → serve, with
//! graceful shutdown on Ctrl-C and SIGTERM.

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result};
use paperclip_server::config::Config;
use paperclip_server::{AppState, app};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

// ACP can allow up to 120 seconds for cooperative cancellation. Leave
// additional time for process termination, output draining and settlement.
const HEARTBEAT_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(135);

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let config = Config::from_env().context("load configuration")?;

    // Decision signing secret (Phase 10 contract S2.2): resolve
    // once, fail-fast — a short env secret or an invalid key file
    // aborts boot here. This is the only boot path allowed to
    // create `<home>/secrets/decision-signing.key`; `AppState::new`
    // never writes the home directory.
    let decision_signing_secret =
        paperclip_server::services::decision_signing::resolve_decision_signing_secret(
            std::env::var(paperclip_server::services::decision_signing::ENV_VAR)
                .ok()
                .as_deref(),
            &paperclip_server::services::decision_signing::decision_signing_key_path(
                &config.paperclip_home,
            ),
            true,
        )
        .context("resolve decision signing secret")?;

    if let Some(parent) = config
        .database_path()
        .and_then(|path| path.parent().map(std::path::Path::to_owned))
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(&parent)
            .with_context(|| format!("create database directory {}", parent.display()))?;
    }

    let store = paperclip_db::Store::connect(&config.database_url)
        .await
        .context("connect database")?;
    let bind = config.bind_addr().context("resolve bind address")?;
    tracing::info!(
        bind = %bind,
        mode = config.deployment_mode.as_str(),
        database = %redact_database_url(&config.database_url),
        "starting paperclip-server"
    );

    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("bind {bind}"))?;

    const EXECUTION_WATCHDOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);
    const UNADMITTED_RUN_STALE_SECS: i64 = 3660;
    const MAX_HEARTBEAT_TASKS: usize = 4;

    // The watchdog must keep running when every dispatcher slot is busy.
    let watchdog_store = store.clone();
    let watchdog = tokio::spawn(async move {
        let mut tick = tokio::time::interval(EXECUTION_WATCHDOG_INTERVAL);
        loop {
            tick.tick().await;
            if let Err(err) = watchdog_store
                .reap_stuck_runs(UNADMITTED_RUN_STALE_SECS)
                .await
            {
                tracing::error!(%err, "stuck-run reap failed");
            }
        }
    });
    let shutdown = CancellationToken::new();
    let dispatch_shutdown = shutdown.clone();
    let dispatch_store = store.clone();
    // Per-run JWT minting context; None when no signing secret is set
    // (runs then execute without a run token, as in Phase 1).
    let run_auth_ctx = paperclip_server::services::heartbeat::RunAuthContext::from_signing_secret(
        config.signing_secret.as_deref(),
        &config.instance_id,
    );
    // Heartbeat declarations guard (Phase 23 E2): resolve the
    // secret provider once before the spawn loop. Failure keeps
    // the boot posture (routes already init lazily): required
    // `user_secret_ref` env bindings then fail closed at run
    // time with `provider_unavailable` instead of executing
    // without the secret.
    let secret_provider = match paperclip_server::services::secrets::global_provider(&config) {
        Ok(provider) => Some(provider),
        Err(err) => {
            tracing::error!(%err, "secret provider unavailable; heartbeat user_secret_ref env bindings will fail closed");
            None
        }
    };
    let dispatcher = tokio::spawn(async move {
        let registry = std::sync::Arc::new(paperclip_adapters::Registry::new());
        let mut runs = tokio::task::JoinSet::new();
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(2));
        'dispatch: loop {
            tokio::select! {
                _ = dispatch_shutdown.cancelled() => break,
                _ = tick.tick() => {}
            }
            while runs.try_join_next().is_some() {}
            let agents = tokio::select! {
                _ = dispatch_shutdown.cancelled() => break,
                agents = dispatch_store.agents_with_queued_runs() => agents,
            };
            match agents {
                Ok(agents) => {
                    for agent_id in agents {
                        if runs.len() == MAX_HEARTBEAT_TASKS {
                            tokio::select! {
                                _ = dispatch_shutdown.cancelled() => break 'dispatch,
                                _ = runs.join_next() => {}
                            }
                        }
                        let task_store = dispatch_store.clone();
                        let task_registry = registry.clone();
                        let task_run_auth = run_auth_ctx.clone();
                        let task_provider = secret_provider.clone();
                        let task_shutdown = dispatch_shutdown.clone();
                        runs.spawn(async move {
                            if let Err(err) =
                                paperclip_server::services::heartbeat::run_once_with_shutdown(
                                    &task_store,
                                    &task_registry,
                                    agent_id,
                                    task_run_auth,
                                    task_provider,
                                    &task_shutdown,
                                )
                                .await
                            {
                                tracing::error!(%err, %agent_id, "heartbeat dispatch failed");
                            }
                        });
                    }
                }
                Err(err) => tracing::error!(%err, "heartbeat queue poll failed"),
            }
        }
        // Each adapter keeps its lease through shutdown and settlement.
        if !drain_heartbeat_runs(&mut runs, HEARTBEAT_SHUTDOWN_DRAIN_TIMEOUT).await {
            let run_ids = paperclip_server::services::heartbeat::registered_run_ids();
            tracing::error!(
                remaining_tasks = runs.len(),
                ?run_ids,
                "heartbeat shutdown drain timed out. Execution leases will recover unfinished runs"
            );
            // Runtime teardown can itself wait for a stuck blocking task.
            std::process::exit(1);
        }
    });

    let ticker = paperclip_server::services::routines::spawn_ticker(
        store.clone(),
        std::time::Duration::from_secs(30),
    );

    let mut state = AppState::new(store, config);
    state.decision_signing_secret = decision_signing_secret;

    // Skill-source worker ticker (Phase 42 E42-9): spawned
    // AFTER AppState::new so the worker shares the once-built
    // scan deps (limited/shared with the routes), config base
    // URL, audit sink, and the global secret provider. Fixed
    // 5 s poll mirroring upstream retryMs. `provider: None`
    // (init Err) stamps every claimed row unavailable and the
    // sweep continues (E42-9 posture).
    let skill_source_ticker = paperclip_server::services::skill_source_worker::spawn_ticker(
        state.store.clone(),
        paperclip_server::services::skill_source_worker::SkillWorkerDeps {
            shared: state.skill_scan_shared.clone(),
            base_url: state.config.github_api_base_url.clone(),
            audit: std::sync::Arc::clone(&state.skill_scan.audit),
            provider: paperclip_server::services::secrets::global_provider(&state.config).ok(),
        },
        std::time::Duration::from_secs(5),
    );

    // Plugin boot seed (Phase 9 contract 3.1): spawn a detached task
    // that starts every configured per-company plugin incarnation.
    // Never-reject: per-plugin failures are logged, boot never fails.
    let boot_plugins = std::sync::Arc::clone(&state.plugins);
    tokio::spawn(async move {
        for plugin_id in boot_plugins.discovered_plugin_ids().await {
            if let Err(err) = boot_plugins.start_configured_companies(&plugin_id).await {
                tracing::error!(%err, %plugin_id, "plugin boot seed failed");
            }
        }
    });

    let signals = tokio::spawn(handle_shutdown_signals(shutdown.clone()));
    let served = axum::serve(
        listener,
        app(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown.clone().cancelled_owned())
    .await;
    shutdown.cancel();
    ticker.abort();
    skill_source_ticker.abort();
    let drained = dispatcher.await;
    watchdog.abort();
    signals.abort();
    drained.context("drain heartbeat dispatcher")?;
    served.context("serve http")
}

async fn drain_heartbeat_runs(runs: &mut JoinSet<()>, timeout: Duration) -> bool {
    tokio::time::timeout(timeout, async { while runs.join_next().await.is_some() {} })
        .await
        .is_ok()
}

/// Mask the password in a database URL for logging: everything between
/// the first `:` after the scheme/`user` and the final `@` becomes `***`.
/// URLs without credentials pass through unchanged.
fn redact_database_url(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        return url.to_owned();
    };
    let rest = &url[scheme_end + 3..];
    let Some(at) = rest.rfind('@') else {
        return url.to_owned();
    };
    let Some(colon) = rest[..at].find(':') else {
        return url.to_owned();
    };
    format!(
        "{}://{}:***{}",
        &url[..scheme_end],
        &rest[..colon],
        &rest[at..]
    )
}

async fn handle_shutdown_signals(shutdown: CancellationToken) {
    #[cfg(unix)]
    use tokio::signal::unix::{SignalKind, signal};
    #[cfg(unix)]
    let mut interrupt = signal(SignalKind::interrupt()).expect("install Ctrl-C handler");
    #[cfg(unix)]
    let mut terminate = signal(SignalKind::terminate()).expect("install SIGTERM handler");
    #[cfg(windows)]
    let mut interrupt = tokio::signal::windows::ctrl_c().expect("install Ctrl-C handler");

    loop {
        #[cfg(unix)]
        let (signal, exit_code) = tokio::select! {
            _ = interrupt.recv() => ("SIGINT", 128 + nix::libc::SIGINT),
            _ = terminate.recv() => ("SIGTERM", 128 + nix::libc::SIGTERM),
        };
        #[cfg(windows)]
        let (signal, exit_code) = {
            interrupt.recv().await;
            ("Ctrl-C", 130)
        };
        #[cfg(not(any(unix, windows)))]
        let (signal, exit_code) = {
            tokio::signal::ctrl_c()
                .await
                .expect("install Ctrl-C handler");
            ("Ctrl-C", 130)
        };

        if shutdown.is_cancelled() {
            tracing::warn!(
                signal,
                "received another shutdown signal. Exiting immediately"
            );
            std::process::exit(exit_code);
        }
        tracing::info!(signal, "received shutdown signal. Shutting down");
        shutdown.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn heartbeat_shutdown_drain_times_out_with_a_stuck_runner() {
        let mut runs = JoinSet::new();
        runs.spawn(std::future::pending());
        let drained = tokio::time::timeout(
            Duration::from_millis(500),
            drain_heartbeat_runs(&mut runs, Duration::from_millis(25)),
        )
        .await
        .expect("dispatcher drain exceeded its timeout");
        assert!(!drained);
        assert_eq!(runs.len(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "subprocess fixture for the second-signal test"]
    async fn shutdown_signal_child() {
        use std::io::Write;

        let shutdown = CancellationToken::new();
        let signals = handle_shutdown_signals(shutdown.clone());
        tokio::pin!(signals);
        assert!(futures::poll!(&mut signals).is_pending());
        println!("signal listeners ready");
        std::io::stdout().flush().unwrap();
        let driving_shutdown = async move {
            shutdown.cancelled().await;
            println!("graceful shutdown started");
            std::io::stdout().flush().unwrap();
        };
        tokio::join!(signals, driving_shutdown);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_second_interrupt_or_terminate_exits_without_waiting() {
        use nix::sys::signal::{Signal, kill};
        use nix::unistd::Pid;
        use std::process::Stdio;
        use tokio::io::{AsyncBufReadExt, BufReader};

        const LIMIT: Duration = Duration::from_secs(3);
        for (first, second) in [
            (Signal::SIGINT, Signal::SIGTERM),
            (Signal::SIGTERM, Signal::SIGINT),
        ] {
            let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::shutdown_signal_child",
                    "--ignored",
                    "--nocapture",
                ])
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let pid = Pid::from_raw(i32::try_from(child.id().unwrap()).unwrap());
            let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
            for (line, signal) in [
                ("signal listeners ready", first),
                ("graceful shutdown started", second),
            ] {
                tokio::time::timeout(LIMIT, async {
                    while !output
                        .next_line()
                        .await
                        .unwrap()
                        .is_some_and(|output| output.ends_with(line))
                    {
                        assert!(
                            child.try_wait().unwrap().is_none(),
                            "signal fixture exited before {line}"
                        );
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("signal fixture did not report {line}"));
                kill(pid, signal).unwrap();
            }
            let exit = tokio::time::timeout(LIMIT, child.wait())
                .await
                .expect("second signal did not finish shutdown")
                .unwrap();
            assert_eq!(exit.code(), Some(128 + second as i32));
        }
    }
}
