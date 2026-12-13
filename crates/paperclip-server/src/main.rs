//! `paperclip-server` binary: tracing → config → connect → serve, with
//! graceful shutdown on Ctrl-C and SIGTERM.

use std::net::SocketAddr;

use anyhow::{Context, Result};
use paperclip_server::config::Config;
use paperclip_server::{AppState, app};
use tracing_subscriber::EnvFilter;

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
    let shutdown = tokio_util::sync::CancellationToken::new();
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
            match dispatch_store.agents_with_queued_runs().await {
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
        while runs.join_next().await.is_some() {}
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

    let http_shutdown = shutdown.clone();
    let served = axum::serve(
        listener,
        app(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown_signal().await;
        http_shutdown.cancel();
    })
    .await;
    shutdown.cancel();
    ticker.abort();
    skill_source_ticker.abort();
    let drained = dispatcher.await;
    watchdog.abort();
    drained.context("drain heartbeat dispatcher")?;
    served.context("serve http")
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

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("install Ctrl-C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>;

    tokio::select! {
        _ = ctrl_c => tracing::info!("received Ctrl-C, shutting down"),
        _ = terminate => tracing::info!("received SIGTERM, shutting down"),
    }
}
