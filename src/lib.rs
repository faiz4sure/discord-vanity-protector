// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 Faiz

pub mod audit;
pub mod build;
pub mod client;
pub mod config;
pub mod event;
pub mod ffi;
pub mod gateway;
pub mod identity;
pub mod notify;
pub mod punish;
pub mod revert;
pub mod totp;
pub mod validator;

use std::sync::Arc;
use tracing::{error, info, warn};
use tracing_subscriber::{EnvFilter, layer::SubscriberExt, util::SubscriberInitExt};

pub async fn run_engine(config_path: &str) -> anyhow::Result<()> {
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

    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(format!("{log_level},wreq=warn")));

    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_target(false))
        .try_init();

    info!("starting dvp discord client");

    if cfg.selfbot.token.trim().is_empty() {
        info!("token is empty in {config_path}, please provide token to connect");
        return Ok(());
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

    info!("fetching discord web build metadata");
    let build_info = build::fetch_web_build().await;
    info!(
        "web metadata resolved: chrome={} build={}",
        build::CHROME_VERSION,
        build_info.client_build_number
    );

    let identity = identity::create_web_identity(&build_info);
    info!("windows chrome web identity generated");

    let http_client = Arc::new(client::create_http_client(
        &identity,
        Some(&cfg.selfbot.token),
    )?);
    let ws_client = client::create_ws_client(&identity)?;
    info!("clients initialized with chrome 157 / windows web profile");

    validator::start_token_validator(Arc::clone(&http_client), Arc::clone(&cfg));
    gateway::start_resilient_gateway(&ws_client, http_client, cfg, identity).await;

    Ok(())
}
