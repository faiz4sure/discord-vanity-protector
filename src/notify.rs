// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 Faiz

use crate::config::Config;
use crate::net::{HttpClient, profile};
use serde_json::{Value, json};
use std::sync::LazyLock;
use std::time::Duration;
use tracing::debug;

// discord treats 0x000000 as unset grey; 0x010101 renders pure black
pub const BLACK_EMBED_COLOR: u32 = 0x010101;

static WEBHOOK_CLIENT: LazyLock<Option<HttpClient>> = LazyLock::new(|| {
    profile::build_plain_http_stack()
        .ok()
        .map(|stack| HttpClient::plain(stack, Duration::from_secs(5)))
});

#[derive(Clone)]
pub struct AttackNotification {
    pub server_id: String,
    pub server_name: Option<String>,
    pub target_vanity: String,
    pub new_vanity: Option<String>,
    pub executor_id: Option<String>,
    pub revert_success: bool,
    pub punishment_action: Option<String>,
    pub punishment_success: Option<bool>,
    pub engine_latency_us: u128,
    pub total_elapsed_ms: u128,
    pub managers: Vec<String>,
}

pub(crate) async fn post_webhook(webhook_url: &str, payload: &Value) {
    let url = webhook_url.trim();
    if url.is_empty() {
        return;
    }

    let Some(client) = WEBHOOK_CLIENT.as_ref() else {
        return;
    };

    let resp = match client
        .post(url)
        .header("Content-Type", "application/json")
        .body(payload.to_string())
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            debug!("webhook send request failed: {e}");
            return;
        }
    };

    if resp.status().is_success() {
        debug!("webhook alert dispatched successfully");
    } else {
        debug!("webhook returned non-success status: {}", resp.status());
    }
}

pub fn spawn_attack_alert(webhook_url: String, notification: AttackNotification) {
    if webhook_url.trim().is_empty() {
        return;
    }

    // execute detached in background to never block core gateway or revert loops
    tokio::spawn(async move {
        send_attack_alert(&webhook_url, notification).await;
    });
}

pub async fn send_attack_alert(webhook_url: &str, notification: AttackNotification) {
    let url = webhook_url.trim();
    if url.is_empty() {
        return;
    }

    let mentions = if notification.managers.is_empty() {
        String::new()
    } else {
        notification
            .managers
            .iter()
            .map(|id| format!("<@{id}>"))
            .collect::<Vec<_>>()
            .join(" ")
    };

    let server_display = notification
        .server_name
        .as_deref()
        .map(|n| format!("{n} (`{}`)", notification.server_id))
        .unwrap_or_else(|| format!("`{}`", notification.server_id));

    let old_v = &notification.target_vanity;
    let new_v = notification
        .new_vanity
        .as_deref()
        .unwrap_or("none (removed)");

    let revert_status = if notification.revert_success {
        format!("✅ Reverted to `{old_v}`")
    } else {
        "❌ Revert Failed".to_string()
    };

    let executor_display = match notification.executor_id.as_deref() {
        Some(id) => format!("<@{id}> (`{id}`)"),
        None => "*Unknown (Fast Mode / Audit Missing)*".to_string(),
    };

    let punishment_display = match (
        notification.punishment_action.as_deref(),
        notification.punishment_success,
    ) {
        (Some(action), Some(true)) => {
            format!("**{}ned**", if action == "kick" { "Kick" } else { "Ban" })
        }
        (Some(action), Some(false)) => {
            format!(
                "**{} Attempt Failed**",
                if action == "kick" { "Kick" } else { "Ban" }
            )
        }
        _ => "*None (Whitelisted / Manager / Fast Mode)*".to_string(),
    };

    let color = BLACK_EMBED_COLOR;

    let engine_time_formatted = if notification.engine_latency_us < 1000 {
        format!("{}µs", notification.engine_latency_us)
    } else {
        format!("{:.2}ms", notification.engine_latency_us as f64 / 1000.0)
    };

    let description = format!(
        "### Vanity Protection Alert\n\n\
        **Server:** {server_display}\n\
        **Vanity:** `{old_v}` ➔ `{new_v}`\n\
        **Revert Status:** {revert_status}\n\
        **Executor:** {executor_display}\n\
        **Punishment:** {punishment_display}\n\
        **Engine Latency:** `{engine_time_formatted}`\n\
        **Total Time:** `{}ms`",
        notification.total_elapsed_ms
    );

    let payload = json!({
        "content": if mentions.is_empty() { Value::Null } else { json!(mentions) },
        "embeds": [{
            "title": "Vanity URL Security Event",
            "description": description,
            "color": color,
            "footer": {
                "text": "DVP • Vanity Chaos Logger"
            }
        }]
    });

    debug!("dispatching background webhook alert to discord");
    post_webhook(url, &payload).await;
}

pub async fn send_token_alert(config: &Config, reason: &str) {
    let Some(url) = config
        .logging
        .as_ref()
        .and_then(|l| l.webhook_url.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return;
    };

    let managers = config
        .security
        .as_ref()
        .map(|s| s.managers.as_slice())
        .unwrap_or(&[]);

    let mentions = if managers.is_empty() {
        String::new()
    } else {
        managers
            .iter()
            .map(|id| format!("<@{id}>"))
            .collect::<Vec<_>>()
            .join(" ")
    };

    let now_ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let description = format!(
        "### Critical Token Alert\n\n\
        **Status:** Gateway Authentication Failed\n\
        **Reason:** {reason}\n\
        **Server ID:** `{}`\n\
        **Timestamp:** <t:{now_ts}:F>\n\n\
        **Action Required:** Update or re-authenticate the Discord token in `config.toml`.",
        config.selfbot.server_id
    );

    let payload = json!({
        "content": if mentions.is_empty() { Value::Null } else { json!(mentions) },
        "embeds": [{
            "title": "Discord Account Token Failure",
            "description": description,
            "color": BLACK_EMBED_COLOR,
            "footer": {
                "text": "DVP • Gateway Auth Monitor"
            }
        }]
    });

    post_webhook(url, &payload).await;
}
