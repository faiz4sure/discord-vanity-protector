// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 Faiz

use crate::{audit, config::Config, notify, punish, revert};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::borrow::Cow;
use std::sync::Arc;
use std::time::Instant;
use tracing::{debug, info, warn};

#[derive(Deserialize)]
struct GuildUpdateData<'a> {
    #[serde(default)]
    id: &'a str,
    #[serde(borrow)]
    name: Option<Cow<'a, str>>,
    #[serde(borrow)]
    vanity_url_code: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct AuditLogEntryData<'a> {
    #[serde(default)]
    guild_id: &'a str,
    #[serde(default)]
    action_type: u64,
    user_id: Option<&'a str>,
    #[serde(default)]
    changes: Vec<AuditLogChange<'a>>,
}

#[derive(Deserialize)]
struct AuditLogChange<'a> {
    #[serde(default)]
    key: &'a str,
    // other guild changes can be non-strings (ints, bools, arrays)
    #[serde(borrow)]
    new_value: Option<&'a RawValue>,
}

struct Context {
    guild_id: String,
    server_name: Option<String>,
    target_vanity: String,
    new_vanity: Option<String>,
    executor: Option<String>,
    start: Instant,
    latency: u128,
}

pub fn update(
    raw_d: &RawValue,
    bot_user_id: &str,
    client: &Arc<wreq::Client>,
    config: &Arc<Config>,
) {
    let mode = config
        .vanity
        .as_ref()
        .map(|v| v.mode.as_str())
        .unwrap_or("audit");
    if mode != "fast" && mode != "normal" {
        return;
    }

    let start = Instant::now();
    let d: GuildUpdateData<'_> = match serde_json::from_str(raw_d.get()) {
        Ok(v) => v,
        Err(_) => return,
    };

    if d.id != config.selfbot.server_id {
        return;
    }

    let target = config
        .vanity
        .as_ref()
        .and_then(|v| v.code.as_deref())
        .unwrap_or_default();

    if target.is_empty() {
        debug!(
            "guild update for {} ignored: vanity code not configured",
            d.id
        );
        return;
    }

    debug!(
        "guild update event received for {}: vanity={:?}",
        d.id, d.vanity_url_code
    );

    if d.vanity_url_code.as_deref() == Some(target) {
        return;
    }

    warn!(
        "vanity change detected via guild_update: expected='{target}', current='{}'",
        d.vanity_url_code.as_deref().unwrap_or("none")
    );

    let latency = start.elapsed().as_micros();
    let server_name = d.name.map(Cow::into_owned);
    let new_v = d.vanity_url_code.map(Cow::into_owned);

    match mode {
        "fast" => {
            let client = Arc::clone(client);
            let cfg = Arc::clone(config);
            let g_id = d.id.to_string();
            let v_code = target.to_string();
            let totp = config.vanity.as_ref().and_then(|v| v.totp_key.clone());
            let pwd = config.vanity.as_ref().and_then(|v| v.password.clone());

            tokio::spawn(async move {
                let ok =
                    revert::revert_vanity(&client, &g_id, &v_code, totp.as_ref(), pwd.as_deref())
                        .await
                        .unwrap_or(false);

                let total = start.elapsed().as_millis();
                alert(
                    &cfg,
                    notify::AttackNotification {
                        server_id: g_id,
                        server_name,
                        target_vanity: v_code,
                        new_vanity: new_v,
                        executor_id: None,
                        revert_success: ok,
                        punishment_action: None,
                        punishment_success: None,
                        engine_latency_us: latency,
                        total_elapsed_ms: total,
                        managers: Vec::new(),
                    },
                );
            });
        }
        "normal" => {
            let client = Arc::clone(client);
            let cfg = Arc::clone(config);
            let g_id = d.id.to_string();
            let v_code = target.to_string();
            let self_id = bot_user_id.to_string();

            tokio::spawn(async move {
                let exec = audit::fetch_latest_guild_update_executor(&client, &g_id)
                    .await
                    .unwrap_or(None);

                let ctx = Context {
                    guild_id: g_id,
                    server_name,
                    target_vanity: v_code,
                    new_vanity: new_v,
                    executor: exec,
                    start,
                    latency,
                };

                act(&client, &cfg, ctx, &self_id).await;
            });
        }
        _ => {}
    }
}

pub fn entry(
    raw_d: &RawValue,
    bot_user_id: &str,
    client: &Arc<wreq::Client>,
    config: &Arc<Config>,
) {
    let mode = config
        .vanity
        .as_ref()
        .map(|v| v.mode.as_str())
        .unwrap_or("audit");
    if mode != "audit" {
        return;
    }

    let start = Instant::now();
    let d: AuditLogEntryData<'_> = match serde_json::from_str(raw_d.get()) {
        Ok(v) => v,
        Err(_) => return,
    };

    if d.guild_id != config.selfbot.server_id {
        return;
    }

    debug!(
        "audit log entry for {}: action_type={}",
        d.guild_id, d.action_type
    );

    // action type 1 is guild update
    if d.action_type != 1 {
        return;
    }

    let mut has_vanity = false;
    let mut new_vanity = None;

    for c in &d.changes {
        if c.key == "vanity_url_code" {
            has_vanity = true;
            new_vanity = c
                .new_value
                .and_then(|raw| serde_json::from_str::<String>(raw.get()).ok());
            break;
        }
    }

    if !has_vanity {
        debug!(
            "guild audit entry for {} does not contain vanity changes",
            d.guild_id
        );
        return;
    }

    let executor = d.user_id.unwrap_or_default();

    if executor.is_empty() || executor == bot_user_id {
        debug!("audit entry triggered by selfbot ({executor}), skipping");
        return;
    }

    let target = config
        .vanity
        .as_ref()
        .and_then(|v| v.code.as_deref())
        .unwrap_or_default();

    if target.is_empty() {
        debug!("vanity code not configured, skipping revert");
        return;
    }

    if new_vanity.as_deref() == Some(target) {
        debug!("audit entry vanity change matches target code ({target}), skipping");
        return;
    }

    let latency = start.elapsed().as_micros();
    let client = Arc::clone(client);
    let cfg = Arc::clone(config);
    let g_id = d.guild_id.to_string();
    let v_code = target.to_string();
    let exec = Some(executor.to_string());
    let self_id = bot_user_id.to_string();

    tokio::spawn(async move {
        let ctx = Context {
            guild_id: g_id,
            server_name: None,
            target_vanity: v_code,
            new_vanity,
            executor: exec,
            start,
            latency,
        };

        act(&client, &cfg, ctx, &self_id).await;
    });
}

async fn act(client: &wreq::Client, cfg: &Config, ctx: Context, self_id: &str) {
    let totp = cfg.vanity.as_ref().and_then(|v| v.totp_key.as_ref());
    let pwd = cfg.vanity.as_ref().and_then(|v| v.password.as_deref());

    let exec = match ctx.executor {
        Some(ref id) if !id.is_empty() => id.as_str(),
        _ => {
            let rev_ok =
                revert::revert_vanity(client, &ctx.guild_id, &ctx.target_vanity, totp, pwd)
                    .await
                    .unwrap_or(false);

            let total = ctx.start.elapsed().as_millis();
            alert(
                cfg,
                notify::AttackNotification {
                    server_id: ctx.guild_id,
                    server_name: ctx.server_name,
                    target_vanity: ctx.target_vanity,
                    new_vanity: ctx.new_vanity,
                    executor_id: None,
                    revert_success: rev_ok,
                    punishment_action: None,
                    punishment_success: None,
                    engine_latency_us: ctx.latency,
                    total_elapsed_ms: total,
                    managers: Vec::new(),
                },
            );
            return;
        }
    };

    if exec == self_id {
        return;
    }

    if cfg.is_manager(exec) {
        info!("vanity changed by manager {exec}, skipping");
        return;
    }

    if cfg.is_whitelisted(exec) {
        warn!("vanity changed by whitelisted user {exec}, reverting without punishment");
        let rev_ok = revert::revert_vanity(client, &ctx.guild_id, &ctx.target_vanity, totp, pwd)
            .await
            .unwrap_or(false);

        let total = ctx.start.elapsed().as_millis();
        alert(
            cfg,
            notify::AttackNotification {
                server_id: ctx.guild_id,
                server_name: ctx.server_name,
                target_vanity: ctx.target_vanity,
                new_vanity: ctx.new_vanity,
                executor_id: Some(exec.to_string()),
                revert_success: rev_ok,
                punishment_action: None,
                punishment_success: None,
                engine_latency_us: ctx.latency,
                total_elapsed_ms: total,
                managers: Vec::new(),
            },
        );
        return;
    }

    warn!("unauthorized vanity change by attacker {exec}, reverting and punishing");
    let punish_action = cfg
        .security
        .as_ref()
        .map(|s| s.punishment.as_str())
        .unwrap_or("ban");

    let (rev_res, pun_res) = tokio::join!(
        revert::revert_vanity(client, &ctx.guild_id, &ctx.target_vanity, totp, pwd),
        punish::punish_executor(
            client,
            &ctx.guild_id,
            exec,
            punish_action,
            "unauthorized vanity url change",
        )
    );

    let total = ctx.start.elapsed().as_millis();
    alert(
        cfg,
        notify::AttackNotification {
            server_id: ctx.guild_id,
            server_name: ctx.server_name,
            target_vanity: ctx.target_vanity,
            new_vanity: ctx.new_vanity,
            executor_id: Some(exec.to_string()),
            revert_success: rev_res.unwrap_or(false),
            punishment_action: Some(punish_action.to_string()),
            punishment_success: Some(pun_res.unwrap_or(false)),
            engine_latency_us: ctx.latency,
            total_elapsed_ms: total,
            managers: Vec::new(),
        },
    );
}

fn alert(cfg: &Config, mut note: notify::AttackNotification) {
    let url = match cfg.logging.as_ref().and_then(|l| l.webhook_url.as_deref()) {
        Some(u) => u,
        None => return,
    };

    note.managers = cfg
        .security
        .as_ref()
        .map(|s| s.managers.clone())
        .unwrap_or_default();

    notify::spawn_attack_alert(url.to_string(), note);
}
