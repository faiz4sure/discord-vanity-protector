// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 Faiz

use crate::account::{AccountClient, ApiResponse, ORIGIN};
use anyhow::Result;
use serde_json::json;
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};

fn header_retry_after(resp: &ApiResponse) -> Option<f64> {
    resp.headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
}

pub async fn revert_vanity(
    account: &AccountClient,
    guild_id: &str,
    target_code: &str,
) -> Result<bool> {
    let start = Instant::now();
    let url = format!("https://discord.com/api/v9/guilds/{guild_id}/vanity-url");
    let body = json!({ "code": target_code }).to_string();

    debug!("dispatching vanity revert request for guild {guild_id}: code={target_code}");

    let send_once = || {
        account.send_with_mfa(|http, mfa_tok| {
            let mut req = http
                .patch(&url)
                .header("Content-Type", "application/json")
                .header("Origin", ORIGIN)
                .body(body.clone());
            if let Some(t) = mfa_tok {
                req = req.header("X-Discord-MFA-Authorization", t);
            }
            req
        })
    };

    let mut resp = send_once().await?;
    if resp.status == 429 {
        let wait = header_retry_after(&resp).unwrap_or(1.0).min(5.0);
        warn!("rate limited (429) on vanity revert, retrying in {wait:.1}s");
        tokio::time::sleep(Duration::from_secs_f64(wait)).await;
        resp = send_once().await?;
    }

    if resp.is_success() {
        let elapsed = start.elapsed().as_millis();
        info!("vanity successfully reverted to '{target_code}' [{elapsed}ms]");
        return Ok(true);
    }

    error!(
        "vanity revert failed: status={} body={}",
        resp.status, resp.body
    );
    Ok(false)
}
