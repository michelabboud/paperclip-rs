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
        database = config.database_url,
        "starting paperclip-server"
    );

    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("bind {bind}"))?;

    // Heartbeat dispatcher: poll for queued runs and execute them.
    // Phase 1 is a single-process loop; Phase 2 adds admission control.
    let dispatch_store = store.clone();
    let dispatcher = tokio::spawn(async move {
        let registry = paperclip_adapters::Registry::new();
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(2));
        loop {
            tick.tick().await;
            match dispatch_store.agents_with_queued_runs().await {
                Ok(agents) => {
                    for agent_id in agents {
                        if let Err(err) = paperclip_server::services::heartbeat::run_once(
                            &dispatch_store,
                            &registry,
                            agent_id,
                        )
                        .await
                        {
                            tracing::error!(%err, %agent_id, "heartbeat dispatch failed");
                        }
                    }
                }
                Err(err) => tracing::error!(%err, "heartbeat queue poll failed"),
            }
        }
    });

    let ticker = paperclip_server::services::routines::spawn_ticker(
        store.clone(),
        std::time::Duration::from_secs(30),
    );

    let state = AppState::new(store, config);
    axum::serve(
        listener,
        app(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .context("serve http")?;
    dispatcher.abort();
    ticker.abort();
    Ok(())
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
