// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 Faiz

use crate::net::HttpClient;
use anyhow::Result;
use std::time::Instant;
use tracing::{debug, error, info};

const ORIGIN: &str = "https://discord.com";

pub async fn punish_executor(
    http_client: &HttpClient,
    guild_id: &str,
    user_id: &str,
    action: &str,
    reason: &str,
) -> Result<bool> {
    let start = Instant::now();
    let action_lower = action.to_ascii_lowercase();
    let encoded_reason = encode_audit_reason(reason);

    debug!("initiating punishment: user={user_id} action={action_lower} guild={guild_id}");

    match action_lower.as_str() {
        "ban" => {
            let url = format!("https://discord.com/api/v9/guilds/{guild_id}/bans/{user_id}");

            let resp = http_client
                .put(&url)
                .header("Content-Type", "application/json")
                .header("Origin", ORIGIN)
                .header("X-Audit-Log-Reason", &encoded_reason)
                .body(r#"{"delete_message_seconds":0}"#)
                .send()
                .await?;

            if resp.status().is_success() {
                let elapsed = start.elapsed().as_millis();
                info!("banned vanity attacker: user_id={user_id} [{elapsed}ms]");
                Ok(true)
            } else {
                let err = resp.text().await.unwrap_or_default();
                error!("failed to ban attacker {user_id}: {err}");
                Ok(false)
            }
        }
        "kick" => {
            let url = format!("https://discord.com/api/v9/guilds/{guild_id}/members/{user_id}");

            let resp = http_client
                .delete(&url)
                .header("Origin", ORIGIN)
                .header("X-Audit-Log-Reason", &encoded_reason)
                .send()
                .await?;

            if resp.status().is_success() {
                let elapsed = start.elapsed().as_millis();
                info!("kicked vanity attacker: user_id={user_id} [{elapsed}ms]");
                Ok(true)
            } else {
                let err = resp.text().await.unwrap_or_default();
                error!("failed to kick attacker {user_id}: {err}");
                Ok(false)
            }
        }
        _ => {
            debug!("unrecognized punishment action: {action}");
            Ok(false)
        }
    }
}

fn encode_audit_reason(reason: &str) -> String {
    let mut out = String::with_capacity(reason.len() * 3);
    for b in reason.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}
