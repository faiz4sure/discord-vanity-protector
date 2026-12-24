// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 Faiz

use anyhow::Result;
use mimalloc::MiMalloc;
use std::time::Duration;
use tokio::sync::watch;
use tracing::{info, warn};

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

#[tokio::main]
async fn main() -> Result<()> {
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut engine = tokio::spawn(dvp::run_engine_with_shutdown("config.toml", shutdown_rx));

    tokio::select! {
        res = &mut engine => {
            res??;
        }
        _ = wait_for_shutdown_signal() => {
            info!("gracefully shutting down dvp client...");
            let _ = shutdown_tx.send(true);
            if tokio::time::timeout(Duration::from_secs(30), engine).await.is_err() {
                warn!("graceful shutdown timed out after 30s, exiting");
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
async fn wait_for_shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};

    let mut sigint = signal(SignalKind::interrupt()).expect("failed to register SIGINT listener");
    let mut sigterm = signal(SignalKind::terminate()).expect("failed to register SIGTERM listener");
    let mut sighup = signal(SignalKind::hangup()).expect("failed to register SIGHUP listener");

    tokio::select! {
        _ = sigint.recv() => info!("shutdown signal received: SIGINT (Ctrl+C)"),
        _ = sigterm.recv() => info!("shutdown signal received: SIGTERM (kill / systemd stop)"),
        _ = sighup.recv() => info!("shutdown signal received: SIGHUP (terminal closed)"),
    }
}

#[cfg(not(unix))]
async fn wait_for_shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
    info!("shutdown signal received: Ctrl+C");
}
