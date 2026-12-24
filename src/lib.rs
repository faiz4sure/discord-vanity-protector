// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 Faiz

pub mod account;
pub mod audit;
pub mod build;
pub mod client;
pub mod config;
pub mod event;
pub mod ffi;
pub mod gateway;
pub mod identity;
pub mod net;
pub mod notify;
pub mod punish;
pub mod revert;
pub mod session;
pub mod totp;

use crate::account::AccountClient;
use crate::gateway::{GatewayRunner, GatewayStatus};
use std::sync::Arc;
use tokio::sync::watch;
use tracing::{error, info, warn};
use tracing_subscriber::{EnvFilter, layer::SubscriberExt, util::SubscriberInitExt};

pub async fn run_engine(config_path: &str) -> anyhow::Result<()> {
    let (_tx, rx) = watch::channel(false);
    run_engine_with_shutdown(config_path, rx).await
}

pub async fn run_engine_with_shutdown(
    config_path: &str,
    shutdown_rx: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let cfg = match config::Config::load(config_path) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            eprintln!("config error: {e}");
            return Ok(());
        }
    };

    std::panic::set_hook(Box::new(|panic_info| {
        let err_msg = panic_info.to_string();
        error!("critical unhandled panic intercepted: {err_msg}");
    }));

    let log_level = cfg
        .logging
        .as_ref()
        .and_then(|l| l.level.as_deref())
        .unwrap_or("info");

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new(format!(
            "{log_level},rama=warn,rama_quic::driver::udp=error,hickory_resolver=warn,hickory_proto=warn,hickory_net=warn"
        ))
    });

    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_target(false))
        .try_init();

    info!("starting dvp discord client");

    if cfg.selfbot.token.trim().is_empty() {
        anyhow::bail!("token is empty in {config_path}, please provide token to connect");
    }

    let vanity_code = cfg
        .vanity
        .as_ref()
        .and_then(|v| v.code.as_deref())
        .unwrap_or("none");
    let vanity_mode = cfg
        .vanity
        .as_ref()
        .map(|v| v.mode.as_str())
        .unwrap_or("audit");
    let punishment = cfg
        .security
        .as_ref()
        .map(|s| s.punishment.as_str())
        .unwrap_or("ban");

    info!(
        "vanity protection initialized: server={} vanity='{}' mode={} punishment={}",
        if cfg.selfbot.server_id.is_empty() {
            "none"
        } else {
            &cfg.selfbot.server_id
        },
        vanity_code,
        vanity_mode,
        punishment
    );

    let has_totp = cfg.vanity.as_ref().is_some_and(|v| v.totp_key.is_some());
    let has_password = cfg
        .vanity
        .as_ref()
        .and_then(|v| v.password.as_deref())
        .is_some_and(|p| !p.trim().is_empty());
    if !has_totp && has_password {
        warn!(
            "using password for mfa is not recommended (discord may reject it with error 60008); configure totp_secret in [vanity] instead (see docs/2FA.md)"
        );
    } else if !has_totp {
        warn!(
            "no mfa credentials configured in [vanity]; set totp_secret so vanity reversion can complete mfa (see docs/2FA.md)"
        );
    }

    // upfront snowflake age check (mfa. tokens checked on READY)
    let mut age_checked = false;
    if let Some(uid) = account::extract_user_id_from_token(&cfg.selfbot.token) {
        account::warn_if_young_account(uid);
        age_checked = true;
    }

    let client_os = cfg.selfbot.client_os;
    net::profile::init_chrome_profile(config_path, client_os).await;
    info!("fetching discord web build metadata");
    let build_info = Arc::new(build::fetch_web_build(client_os).await);
    info!(
        "web metadata resolved: chrome={} build={} os={}",
        build::chrome_version_for_os(client_os),
        build_info.client_build_number,
        client_os.as_str()
    );

    let identity = identity::create_web_identity(&build_info, client_os);
    info!("chrome web identity generated (os={})", client_os.as_str());

    let cookies_path = std::path::Path::new(config_path)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."))
        .join("cookies.json");
    let jar = client::CookieJar::load(cookies_path);
    let session_store = session::SessionStore::load(config::Config::sessions_path(config_path));

    let resolved = session_store
        .resolve_token(&cfg.selfbot.token, cfg.selfbot.handoff, &identity, &jar)
        .await?;
    let mut active_token = resolved.token;
    let mut from_cache = resolved.from_cache;

    let totp_key = cfg.vanity.as_ref().and_then(|v| v.totp_key.clone());
    let password = cfg
        .vanity
        .as_ref()
        .and_then(|v| v.password.clone())
        .filter(|p| !p.trim().is_empty());

    let (status_rx, shutdown_tx, handle) = loop {
        let http = client::create_http_client(&identity, Some(&active_token), Arc::clone(&jar))?;
        let ws = client::create_ws_client(&identity)?;
        info!(
            "clients initialized with chrome {} / {} web profile (rama h3/h2/ws)",
            build::chrome_version_for_os(client_os),
            client_os.as_str()
        );

        let account = Arc::new(AccountClient::new(
            active_token.clone(),
            http,
            totp_key.clone(),
            password.clone(),
        ));

        let (status_tx, mut status_rx) = watch::channel(GatewayStatus::Connecting);
        let (gw_shutdown_tx, gw_shutdown_rx) = watch::channel(*shutdown_rx.borrow());

        let mut ext_rx = shutdown_rx.clone();
        let fwd_tx = gw_shutdown_tx.clone();
        tokio::spawn(async move {
            while ext_rx.changed().await.is_ok() {
                if *ext_rx.borrow() {
                    let _ = fwd_tx.send(true);
                    break;
                }
            }
        });

        let runner = GatewayRunner {
            token: active_token.clone(),
            ws_client: ws,
            identity: identity.clone(),
            config: Arc::clone(&cfg),
            account: Arc::clone(&account),
            cookies: Arc::clone(&jar),
            session_store: Arc::clone(&session_store),
            shutdown_rx: gw_shutdown_rx,
            status_tx,
            age_checked,
            suppress_initial_auth_alert: cfg.selfbot.handoff && from_cache,
        };

        let handle = tokio::spawn(gateway::run_gateway(runner));

        let mut start_shutdown_rx = shutdown_rx.clone();
        let startup_res = tokio::time::timeout(std::time::Duration::from_secs(45), async {
            loop {
                match status_rx.borrow().clone() {
                    GatewayStatus::Ready { .. } => return Ok(()),
                    GatewayStatus::Fatal(err) => {
                        anyhow::bail!("failed to connect to gateway: {err}")
                    }
                    GatewayStatus::Stopped => {
                        if *start_shutdown_rx.borrow() {
                            return Ok(());
                        }
                        anyhow::bail!("gateway stopped before reaching ready")
                    }
                    _ => {}
                }
                tokio::select! {
                    changed = status_rx.changed() => {
                        if changed.is_err() {
                            anyhow::bail!("gateway exited before reaching ready");
                        }
                    }
                    res = start_shutdown_rx.changed() => {
                        if res.is_err() || *start_shutdown_rx.borrow() {
                            return Ok(());
                        }
                    }
                }
            }
        })
        .await;

        match startup_res {
            Ok(Ok(())) => {
                if *shutdown_rx.borrow() {
                    let _ = handle.await;
                    return Ok(());
                }
                break (status_rx, gw_shutdown_tx, handle);
            }
            Ok(Err(e)) => {
                let _ = gw_shutdown_tx.send(true);
                handle.abort();
                let err_str = e.to_string();
                let is_auth_close = err_str.contains("4004") || err_str.contains("4003");
                if cfg.selfbot.handoff && from_cache && is_auth_close {
                    if let Ok(Some(fresh)) = session_store
                        .rehandoff_once(&cfg.selfbot.token, &identity, &jar)
                        .await
                    {
                        active_token = fresh;
                        from_cache = false;
                        continue;
                    }
                    notify::send_token_alert(&cfg, &err_str).await;
                }
                return Err(e);
            }
            Err(_) => {
                let _ = gw_shutdown_tx.send(true);
                handle.abort();
                anyhow::bail!("timed out waiting for gateway ready (45s)");
            }
        }
    };
    let _ = shutdown_tx;

    let _ = handle.await;
    if let GatewayStatus::Fatal(err) = status_rx.borrow().clone() {
        anyhow::bail!("gateway stopped: {err}");
    }

    Ok(())
}
