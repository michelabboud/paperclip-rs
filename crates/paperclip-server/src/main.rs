//! `paperclip-server` binary: tracing → config → connect → serve, with
//! graceful shutdown on Ctrl-C and SIGTERM.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use paperclip_server::config::Config;
use paperclip_server::services::local_callers::with_connections;
use paperclip_server::services::project_checkout::{GitHubAccess, RunHost};
use paperclip_server::{AppState, app};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

// ACP can allow up to 120 seconds for cooperative cancellation. Leave
// additional time for process termination, output draining and settlement.
const HEARTBEAT_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(135);
// Terminals and service managers can signal the CLI and server together,
// with the CLI forwarding its copy to the server.
const SHUTDOWN_SIGNAL_REPEAT_WINDOW: Duration = Duration::from_secs(2);

/// Unless `RUST_LOG` says otherwise. Drawing warns of each letter that a font
/// lacks, and anybody may choose a name.
const LOGGED: &str = "info,usvg=error,resvg=error,fontdb=error";

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(LOGGED)),
        )
        .init();

    let mut config = Config::from_env().context("load configuration")?;
    config
        .keep_signing_secret()
        .context("keep a secret for the tokens of runs (or set PAPERCLIP_SIGNING_SECRET)")?;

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
    // Agent setup progress startup sweep (W4-24): delete handoffs
    // expired >24h ago; failure is logged, never boot-blocking.
    match store.sweep_expired_agent_setup_progress().await {
        Ok(swept) if swept > 0 => {
            tracing::info!(swept, "agent setup progress startup sweep complete");
        }
        Ok(_) => {}
        Err(err) => {
            tracing::error!(%err, "agent setup progress startup sweep failed");
        }
    }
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
    // One is left for what somebody asks for.
    const MAX_TIMER_TASKS: usize = MAX_HEARTBEAT_TASKS - 1;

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
            if let Err(err) = watchdog_store.settle_abandoned_operations().await {
                tracing::error!(?err, "commands of a stopped server still count as running");
            }
        }
    });
    // Before a run or anybody else can start or stop one.
    let known = paperclip_server::services::workspace_services::find_again(&store).await;
    let services_known = known.is_ok();
    if let Err(err) = known {
        tracing::error!(%err, "could not look for the services that were running");
    }
    let shutdown = CancellationToken::new();
    let dispatch_shutdown = shutdown.clone();
    let dispatch_store = store.clone();
    // Runs come back with a token. Without one they would be nobody.
    let run_auth_ctx = paperclip_server::services::heartbeat::RunAuthContext::from_signing_secret(
        config.signing_secret.as_deref(),
        &config.instance_id,
    );
    let api_url = ["PAPERCLIP_API_URL", "PAPERCLIP_RUNTIME_API_URL"]
        .into_iter()
        .filter_map(|key| std::env::var(key).ok())
        .find(|url| !url.trim().is_empty())
        .unwrap_or_else(|| paperclip_server::services::heartbeat::local_url(bind));
    let run_auth_ctx = run_auth_ctx.map(|context| context.reached_at(api_url));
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
    let mut state = AppState::new(store.clone(), config);
    let dispatch_host = RunHost::at(&state.config.paperclip_home)
        .with_github(GitHubAccess::of(&state))
        .trusting_all(state.config.is_local_trusted());
    let files_host = dispatch_host.clone();
    let drain = state.drain.clone();
    let dispatcher = tokio::spawn(async move {
        let registry = std::sync::Arc::new(paperclip_adapters::Registry::new());
        let mut runs = tokio::task::JoinSet::new();
        let timer_slots = std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_TIMER_TASKS));
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(2));
        'dispatch: loop {
            tokio::select! {
                _ = dispatch_shutdown.cancelled() => break,
                _ = tick.tick() => {}
            }
            while runs.try_join_next().is_some() {}
            if drain.is_on() {
                continue;
            }
            let agents = tokio::select! {
                _ = dispatch_shutdown.cancelled() => break,
                agents = dispatch_store.agents_with_queued_runs() => agents,
            };
            match agents {
                Ok(agents) => {
                    for (agent_id, is_timer) in agents {
                        // It is asked again at the next look.
                        let slot = match is_timer {
                            true => match timer_slots.clone().try_acquire_owned() {
                                Ok(slot) => Some(slot),
                                Err(_) => continue,
                            },
                            false => None,
                        };
                        if runs.len() == MAX_HEARTBEAT_TASKS {
                            tokio::select! {
                                _ = dispatch_shutdown.cancelled() => break 'dispatch,
                                _ = runs.join_next() => {}
                            }
                        }
                        // It can have begun while this waited.
                        let Some(under_way) = drain.run() else {
                            continue 'dispatch;
                        };
                        let task_store = dispatch_store.clone();
                        let task_registry = registry.clone();
                        let task_run_auth = run_auth_ctx.clone();
                        let task_provider = secret_provider.clone();
                        let task_host = dispatch_host.clone();
                        let task_shutdown = dispatch_shutdown.clone();
                        runs.spawn(async move {
                            let _held = (slot, under_way);
                            if let Err(err) =
                                paperclip_server::services::heartbeat::run_once_with_shutdown(
                                    &task_store,
                                    &task_registry,
                                    agent_id,
                                    task_run_auth,
                                    task_provider,
                                    Some(&task_host),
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
        finish_heartbeat_shutdown(&mut runs, HEARTBEAT_SHUTDOWN_DRAIN_TIMEOUT).await;
    });

    let ticker = paperclip_server::services::routines::spawn_ticker(
        store.clone(),
        state.drain.clone(),
        std::time::Duration::from_secs(30),
    );

    state.decision_signing_secret = decision_signing_secret;
    state.shutdown = shutdown.clone();
    let workspace_jobs = state.workspace_jobs.clone();
    if services_known {
        // Not waited for: a development server takes its time.
        let wanted = paperclip_server::services::workspace_services::start_wanted(state.clone());
        workspace_jobs.spawn(wanted);
    }
    workspace_jobs.spawn(paperclip_server::services::workspace_sweep::run(
        state.clone(),
    ));
    workspace_jobs.spawn(paperclip_server::services::agent_file_copies::watch(
        state.store.clone(),
        files_host,
        paperclip_server::services::secrets::global_provider(&state.config).ok(),
        shutdown.clone(),
    ));
    workspace_jobs.spawn(paperclip_server::services::built_in_setup::update_all(
        state.clone(),
    ));
    workspace_jobs.spawn(paperclip_server::services::built_in_skills::watch(
        state.clone(),
        shutdown.clone(),
    ));
    workspace_jobs.spawn(paperclip_server::services::chat_sending::watch(
        state.clone(),
        shutdown.clone(),
    ));
    workspace_jobs.spawn(paperclip_server::services::approved_actions::watch(
        state.clone(),
        shutdown.clone(),
    ));
    workspace_jobs.spawn(paperclip_server::services::status_cards::watch(
        state.clone(),
        shutdown.clone(),
    ));
    let get = |key: &str| std::env::var(key).ok();
    if let Some(every) = paperclip_server::services::agent_timers::interval_from(get) {
        workspace_jobs.spawn(paperclip_server::services::agent_timers::watch(
            state.store.clone(),
            state.drain.clone(),
            every,
            shutdown.clone(),
        ));
        workspace_jobs.spawn(paperclip_server::services::task_monitors::watch(
            state.clone(),
            every,
            shutdown.clone(),
        ));
        workspace_jobs.spawn(paperclip_server::services::task_watchdogs::watch(
            state.clone(),
            every,
            shutdown.clone(),
        ));
        workspace_jobs.spawn(paperclip_server::services::standing_tasks::watch(
            state.clone(),
            every,
            shutdown.clone(),
        ));
    }
    workspace_jobs.spawn(paperclip_server::routes_task_claims::watch(state.clone()));
    workspace_jobs.spawn(paperclip_server::services::case_handoffs::watch(
        state.clone(),
        shutdown.clone(),
    ));
    workspace_jobs.spawn(paperclip_server::routes_schedules::watch(state.clone()));
    workspace_jobs.spawn(paperclip_server::services::database_backups::watch(
        state.clone(),
    ));
    workspace_jobs.spawn(paperclip_server::services::plan_sign_ins::watch(
        state.clone(),
    ));
    workspace_jobs.spawn(paperclip_server::services::channel_pools::watch(
        state.clone(),
    ));
    workspace_jobs.spawn(paperclip_server::services::run_costs::watch(
        state.store.clone(),
        shutdown.clone(),
    ));
    workspace_jobs.spawn(paperclip_server::services::run_retries::watch(
        state.store.clone(),
        state.drain.clone(),
        shutdown.clone(),
    ));
    workspace_jobs.spawn(paperclip_server::services::decision_model::watch(
        state.store.clone(),
        shutdown.clone(),
    ));
    workspace_jobs.spawn(paperclip_server::services::fast_responses::watch(
        state.store.clone(),
        shutdown.clone(),
    ));
    workspace_jobs.spawn(paperclip_server::services::attention_shelf::watch(
        state.clone(),
        shutdown.clone(),
    ));
    workspace_jobs.spawn(paperclip_server::services::import_transfers::watch(
        state.clone(),
        shutdown.clone(),
    ));
    workspace_jobs.spawn(paperclip_server::services::run_services::watch_unused(
        state.store.clone(),
        shutdown.clone(),
    ));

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

    // Stored-content deletion ticker (W3-14): 5 s poll claiming
    // due deletion jobs; aborted on shutdown below.
    let content_deletion_ticker = paperclip_server::services::content_deletion_worker::spawn_ticker(
        state.store.clone(),
        std::time::Duration::from_secs(5),
    );

    // Plugin job scheduler ticker (W3-39): 30 s poll mirroring
    // TS tickIntervalMs; aborted on shutdown below.
    let plugin_job_ticker = paperclip_server::plugin_jobs::spawn_ticker(
        std::sync::Arc::clone(&state.plugin_jobs),
        std::sync::Arc::clone(&state.plugins),
        state.drain.clone(),
        std::time::Duration::from_secs(30),
    );

    // Plugin boot seed (Phase 9 contract 3.1): spawn a detached task
    // that starts every configured per-company plugin incarnation.
    // Never-reject: per-plugin failures are logged, boot never fails.
    let boot_plugins = std::sync::Arc::clone(&state.plugins);
    let boot_store = state.store.clone();
    tokio::spawn(async move {
        // W3-39 boot seed: sync declared jobs for every
        // registry row (covers plugins never started at boot);
        // disk-start syncs again idempotently.
        match boot_store.list_plugins(None).await {
            Ok(rows) => {
                for row in rows {
                    let declarations =
                        paperclip_server::plugin_jobs::declarations_from_manifest_json(
                            &row.manifest_json,
                        );
                    if let Err(err) = boot_store
                        .sync_job_declarations(row.id, &declarations)
                        .await
                    {
                        tracing::warn!(plugin = %row.plugin_key, error = %err, "boot job declaration sync failed");
                    }
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "boot job declaration sync list failed");
            }
        }
        for plugin_id in boot_plugins.discovered_plugin_ids().await {
            if let Err(err) = boot_plugins.start_configured_companies(&plugin_id).await {
                tracing::error!(%err, %plugin_id, "plugin boot seed failed");
            }
        }
    });

    let signals = tokio::spawn(handle_shutdown_signals(shutdown.clone()));
    let served = axum::serve(listener, with_connections(app(state)))
        .with_graceful_shutdown(shutdown.clone().cancelled_owned());
    // Somebody who does not read what they asked for would hold it up for ever.
    let is_late = async {
        shutdown.cancelled().await;
        tokio::time::sleep(REQUEST_DRAIN_TIMEOUT).await;
    };
    let served = tokio::select! {
        served = served.into_future() => served,
        () = is_late => {
            tracing::warn!("requests did not end in time");
            Ok(())
        }
    };
    shutdown.cancel();
    ticker.abort();
    skill_source_ticker.abort();
    content_deletion_ticker.abort();
    plugin_job_ticker.abort();
    let drained = dispatcher.await;
    // Each was told to stop, and files how it ended.
    workspace_jobs.close();
    if tokio::time::timeout(WORKSPACE_JOB_DRAIN_TIMEOUT, workspace_jobs.wait())
        .await
        .is_err()
    {
        tracing::error!(
            remaining = workspace_jobs.len(),
            "workspace jobs did not end in time"
        );
    }
    paperclip_server::services::github_renewal::finish().await;
    watchdog.abort();
    signals.abort();
    drained.context("drain heartbeat dispatcher")?;
    served.context("serve http")
}

/// How long requests can go on when the server is to end.
const REQUEST_DRAIN_TIMEOUT: Duration = Duration::from_secs(60);
/// The grace a stopped job has, and time to file its end.
const WORKSPACE_JOB_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

async fn drain_heartbeat_runs(runs: &mut JoinSet<()>, timeout: Duration) -> bool {
    tokio::time::timeout(timeout, async { while runs.join_next().await.is_some() {} })
        .await
        .is_ok()
}

async fn finish_heartbeat_shutdown(runs: &mut JoinSet<()>, timeout: Duration) {
    if !drain_heartbeat_runs(runs, timeout).await {
        let run_ids = paperclip_server::services::heartbeat::try_registered_run_ids();
        tracing::error!(
            remaining_tasks = runs.len(),
            ?run_ids,
            "heartbeat shutdown drain timed out. Execution leases will recover unfinished runs"
        );
        // Runtime teardown can itself wait for a stuck blocking task.
        force_shutdown(1);
    }
}

fn force_shutdown(exit_code: i32) -> ! {
    paperclip_adapters::kill_local_groups_for_exit();
    std::process::exit(exit_code);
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

    let mut first_signal_at = None;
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
        handle_shutdown_request(&shutdown, &mut first_signal_at, signal, exit_code);
    }
}

fn handle_shutdown_request(
    shutdown: &CancellationToken,
    first_signal_at: &mut Option<Instant>,
    signal: &str,
    exit_code: i32,
) {
    let received_at = Instant::now();
    if let Some(first) = *first_signal_at {
        if received_at.duration_since(first) < SHUTDOWN_SIGNAL_REPEAT_WINDOW {
            tracing::debug!(signal, "ignoring duplicate shutdown signal");
            return;
        }
        tracing::warn!(
            signal,
            "received another shutdown signal. Exiting immediately"
        );
        force_shutdown(exit_code);
    }
    *first_signal_at = Some(received_at);
    tracing::info!(signal, "received shutdown signal. Shutting down");
    shutdown.cancel();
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
    mod subprocess {
        use super::*;
        use nix::sys::signal::{Signal, kill};
        use nix::unistd::Pid;
        use std::io::Write;
        use std::process::Stdio;
        #[cfg(target_os = "linux")]
        use tokio::io::AsyncWriteExt;
        use tokio::io::{AsyncBufReadExt, BufReader, Lines};
        use tokio::process::{Child, ChildStdout};
        use tokio::time::Instant;

        const LIMIT: Duration = Duration::from_secs(8);
        const DELIBERATE_REPEAT: Duration = Duration::from_millis(2100);

        fn announce(message: &str) {
            println!("{message}");
            std::io::stdout().flush().unwrap();
        }

        #[tokio::test]
        #[ignore = "subprocess fixture for the shutdown tests"]
        async fn shutdown_child() {
            let shutdown = CancellationToken::new();
            let mode = std::env::var("PAPERCLIP_SHUTDOWN_FIXTURE").unwrap_or_default();
            #[cfg(target_os = "linux")]
            if mode == "deadline" || mode == "requests" {
                let mut runs = JoinSet::new();
                start_fixture_agents(&mut runs, &shutdown).await;
                // Let the parent verify the processes are alive before
                // starting the deadline or feeding shutdown requests.
                tokio::task::spawn_blocking(|| {
                    let mut ready = String::new();
                    assert_ne!(std::io::stdin().read_line(&mut ready).unwrap(), 0);
                })
                .await
                .unwrap();
                if mode == "deadline" {
                    shutdown.cancel();
                    finish_heartbeat_shutdown(&mut runs, Duration::from_millis(100)).await;
                } else {
                    simulated_requests(shutdown, false).await;
                }
                return;
            }
            if mode == "duplicates" {
                simulated_requests(shutdown, true).await;
                return;
            }
            let signals = handle_shutdown_signals(shutdown.clone());
            tokio::pin!(signals);
            assert!(futures::poll!(&mut signals).is_pending());
            let driving_shutdown = async move {
                #[cfg(target_os = "linux")]
                if mode == "signal" {
                    let mut runs = JoinSet::new();
                    start_fixture_agents(&mut runs, &shutdown).await;
                    announce("signal listeners ready");
                    shutdown.cancelled().await;
                    announce("graceful shutdown started");
                    let _ = runs.join_next().await;
                    return;
                }
                announce("signal listeners ready");
                shutdown.cancelled().await;
                announce("graceful shutdown started");
            };
            tokio::join!(signals, driving_shutdown);
        }

        async fn simulated_requests(shutdown: CancellationToken, duplicate: bool) {
            let started = Instant::now();
            let interrupt_exit = 128 + Signal::SIGINT as i32;
            let mut first_signal_at = None;
            handle_shutdown_request(&shutdown, &mut first_signal_at, "SIGINT", interrupt_exit);
            if duplicate {
                tokio::time::sleep_until(started + Duration::from_millis(250)).await;
                handle_shutdown_request(&shutdown, &mut first_signal_at, "SIGINT", interrupt_exit);
            }
            tokio::time::sleep_until(started + DELIBERATE_REPEAT).await;
            handle_shutdown_request(
                &shutdown,
                &mut first_signal_at,
                "SIGTERM",
                128 + Signal::SIGTERM as i32,
            );
        }

        #[tokio::test]
        async fn duplicate_request_does_not_preempt_a_later_deliberate_request() {
            let (mut child, _, _stdout) = start_fixture("duplicates");
            assert_eq!(
                wait_for_exit(&mut child).await.code(),
                Some(128 + Signal::SIGTERM as i32)
            );
        }

        fn start_fixture(mode: &str) -> (Child, Pid, Lines<BufReader<ChildStdout>>) {
            let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "tests::subprocess::shutdown_child",
                    "--ignored",
                    "--nocapture",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .kill_on_drop(true);
            if mode.is_empty() {
                command.env_remove("PAPERCLIP_SHUTDOWN_FIXTURE");
            } else {
                command.env("PAPERCLIP_SHUTDOWN_FIXTURE", mode);
            }
            let mut child = command.spawn().unwrap();
            let pid = Pid::from_raw(i32::try_from(child.id().unwrap()).unwrap());
            let lines = BufReader::new(child.stdout.take().unwrap()).lines();
            (child, pid, lines)
        }

        async fn read_fixture_line(
            lines: &mut Lines<BufReader<ChildStdout>>,
            marker: &str,
        ) -> String {
            tokio::time::timeout(LIMIT, async {
                while let Some(line) = lines.next_line().await.unwrap() {
                    if let Some((_, suffix)) = line.split_once(marker) {
                        return suffix.to_owned();
                    }
                }
                panic!("signal fixture exited before {marker}");
            })
            .await
            .unwrap_or_else(|_| panic!("signal fixture did not report {marker}"))
        }

        async fn wait_for_exit(child: &mut Child) -> std::process::ExitStatus {
            tokio::time::timeout(LIMIT, child.wait())
                .await
                .expect("signal fixture did not exit")
                .unwrap()
        }

        #[tokio::test]
        async fn immediate_repeat_keeps_draining_and_later_signal_forces_exit() {
            for (first, second) in [
                (Signal::SIGINT, Signal::SIGTERM),
                (Signal::SIGTERM, Signal::SIGINT),
            ] {
                let (mut child, pid, mut lines) = start_fixture("");
                read_fixture_line(&mut lines, "signal listeners ready").await;
                kill(pid, first).unwrap();
                read_fixture_line(&mut lines, "graceful shutdown started").await;
                let deliberate_repeat = Instant::now() + DELIBERATE_REPEAT;
                // The first signal was consumed before either repeat is sent.
                kill(pid, first).unwrap();
                assert!(
                    tokio::time::timeout(Duration::from_millis(250), child.wait())
                        .await
                        .is_err(),
                    "an immediate repeat forced shutdown"
                );
                tokio::time::sleep_until(deliberate_repeat).await;
                kill(pid, second).unwrap();
                assert_eq!(
                    wait_for_exit(&mut child).await.code(),
                    Some(128 + second as i32)
                );
            }
        }

        #[cfg(target_os = "linux")]
        async fn start_fixture_agents(runs: &mut JoinSet<()>, shutdown: &CancellationToken) {
            use paperclip_adapters::{Adapter, AdapterEvent, ExecCtx, ProcessAdapter};
            use serde_json::json;
            use tokio::sync::mpsc;
            use uuid::Uuid;

            // The first command reaps normally while its detached output-free
            // helper survives. The second command and its member ignore TERM.
            for (marker, script) in [
                (
                    "natural-helper",
                    r#"sleep 40 </dev/null >/dev/null 2>&1 & echo "$!""#,
                ),
                (
                    "live-agent",
                    r#"trap '' TERM; sleep 40 >/dev/null & echo "$$ $!"; exec >/dev/null; wait"#,
                ),
            ] {
                let ctx = ExecCtx::new(
                    Uuid::new_v4(),
                    Uuid::new_v4(),
                    Uuid::new_v4(),
                    json!({}),
                    std::env::current_dir().unwrap(),
                );
                let adapter = ProcessAdapter::new(json!({
                    "command": "/bin/sh", "args": ["-c", script], "graceSec": 30,
                }))
                .unwrap();
                let (sender, mut events) = mpsc::channel(8);
                let mut ctx = ctx;
                ctx.cancellation = shutdown.clone();
                runs.spawn(async move {
                    adapter.execute(&ctx, sender).await.unwrap();
                });
                while let Some(event) = events.recv().await {
                    if let AdapterEvent::Log { stream, chunk } = event
                        && stream == "stdout"
                    {
                        if marker == "natural-helper" {
                            runs.join_next().await.unwrap().unwrap();
                        }
                        announce(&format!("{marker} {}", chunk.trim()));
                        break;
                    }
                }
            }
        }

        #[cfg(target_os = "linux")]
        struct FixturePids(Vec<Pid>);

        #[cfg(target_os = "linux")]
        impl FixturePids {
            fn from_line(line: &str) -> Self {
                Self(
                    line.split_whitespace()
                        .map(|pid| Pid::from_raw(pid.parse().unwrap()))
                        .collect(),
                )
            }

            fn alive(pid: Pid) -> bool {
                std::fs::read_to_string(format!("/proc/{pid}/stat"))
                    .ok()
                    .and_then(|stat| {
                        stat.rsplit_once(')')
                            .map(|(_, fields)| !fields.trim_start().starts_with(['Z', 'X']))
                    })
                    .unwrap_or(false)
            }
        }

        #[cfg(target_os = "linux")]
        impl Drop for FixturePids {
            fn drop(&mut self) {
                for &pid in &self.0 {
                    if Self::alive(pid) {
                        let _ = kill(pid, Signal::SIGKILL);
                    }
                }
            }
        }

        #[cfg(target_os = "linux")]
        async fn check_forced_shutdown(mode: &str, exit_code: i32) {
            let (mut child, pid, mut lines) = start_fixture(mode);
            let natural =
                FixturePids::from_line(&read_fixture_line(&mut lines, "natural-helper ").await);
            let active =
                FixturePids::from_line(&read_fixture_line(&mut lines, "live-agent ").await);
            assert_eq!(natural.0.len(), 1);
            assert_eq!(active.0.len(), 2);
            assert!(
                natural
                    .0
                    .iter()
                    .chain(&active.0)
                    .copied()
                    .all(FixturePids::alive)
            );

            if mode == "signal" {
                read_fixture_line(&mut lines, "signal listeners ready").await;
                kill(pid, Signal::SIGINT).unwrap();
                read_fixture_line(&mut lines, "graceful shutdown started").await;
                tokio::time::sleep(DELIBERATE_REPEAT).await;
                kill(pid, Signal::SIGTERM).unwrap();
            } else {
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(b"start\n")
                    .await
                    .unwrap();
            }
            assert_eq!(wait_for_exit(&mut child).await.code(), Some(exit_code));
            tokio::time::timeout(Duration::from_secs(1), async {
                while active.0.iter().copied().any(FixturePids::alive) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("an agent group member survived forced shutdown");
            assert!(
                FixturePids::alive(natural.0[0]),
                "natural helper was killed"
            );
        }

        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn later_signal_kills_live_agent_group_and_preserves_natural_helper() {
            check_forced_shutdown("signal", 128 + Signal::SIGTERM as i32).await;
        }

        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn drain_deadline_kills_live_agent_group_and_preserves_natural_helper() {
            check_forced_shutdown("deadline", 1).await;
        }

        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn deliberate_request_kills_live_agent_group_and_preserves_natural_helper() {
            check_forced_shutdown("requests", 128 + Signal::SIGTERM as i32).await;
        }
    }
}
