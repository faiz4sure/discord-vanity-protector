// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 Faiz

use crate::net::{HttpClient, RequestBuilder};
use crate::totp::TotpKey;
use anyhow::Result;
use base64::Engine;
use rama::http::HeaderMap;
use serde::Deserialize;
use serde_json::json;
use std::sync::RwLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;
use tracing::{debug, error, warn};

pub const ORIGIN: &str = "https://discord.com";
pub const DISCORD_EPOCH_MS: u64 = 1_420_070_400_000;
pub const MIN_ACCOUNT_AGE_DAYS: u64 = 90;
const MFA_CACHE_TTL: Duration = Duration::from_secs(300);
const MS_PER_DAY: u64 = 86_400_000;

#[derive(Deserialize)]
struct MfaChallengeBody {
    code: Option<u32>,
    mfa: Option<MfaRequest>,
}

#[derive(Deserialize)]
struct MfaRequest {
    ticket: String,
    #[serde(default)]
    methods: Vec<MfaMethod>,
}

#[derive(Deserialize)]
struct MfaMethod {
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Deserialize)]
struct MfaFinishResponse {
    token: String,
}

pub struct ApiResponse {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: String,
}

impl ApiResponse {
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

struct MfaEntry {
    token: String,
    expires_at: Instant,
}

pub struct AccountClient {
    pub token: String,
    pub http: HttpClient,
    totp_key: Option<TotpKey>,
    password: Option<String>,
    mfa_cache: RwLock<Option<MfaEntry>>,
    mfa_mutex: Mutex<()>,
}

impl AccountClient {
    pub fn new(
        token: impl Into<String>,
        http: HttpClient,
        totp_key: Option<TotpKey>,
        password: Option<String>,
    ) -> Self {
        Self {
            token: token.into(),
            http,
            totp_key,
            password,
            mfa_cache: RwLock::new(None),
            mfa_mutex: Mutex::new(()),
        }
    }

    pub fn cached_mfa(&self) -> Option<String> {
        let guard = self.mfa_cache.read().ok()?;
        guard
            .as_ref()
            .filter(|e| Instant::now() < e.expires_at)
            .map(|e| e.token.clone())
    }

    fn set_mfa(&self, token: String) {
        if let Ok(mut guard) = self.mfa_cache.write() {
            *guard = Some(MfaEntry {
                token,
                expires_at: Instant::now() + MFA_CACHE_TTL,
            });
        }
    }

    pub fn invalidate_mfa(&self) {
        if let Ok(mut guard) = self.mfa_cache.write() {
            *guard = None;
        }
    }

    pub async fn send_with_mfa<F>(&self, build_req: F) -> Result<ApiResponse>
    where
        F: for<'a> Fn(&'a HttpClient, Option<&'a str>) -> RequestBuilder<'a>,
    {
        let cached = self.cached_mfa();
        let used_cache = cached.is_some();

        let resp = build_req(&self.http, cached.as_deref()).send().await?;
        let status = resp.status().as_u16();
        if (200..300).contains(&status) {
            return Ok(ApiResponse {
                status,
                headers: HeaderMap::new(),
                body: String::new(),
            });
        }
        let headers = resp.headers().clone();
        let body = resp.text().await.unwrap_or_default();

        if status != 401 {
            if used_cache && !(status == 429 || status == 403) {
                self.invalidate_mfa();
            }
            return Ok(ApiResponse {
                status,
                headers,
                body,
            });
        }

        let parsed = match serde_json::from_str::<MfaChallengeBody>(&body) {
            Ok(p) if p.code == Some(60003) => p,
            _ => {
                return Ok(ApiResponse {
                    status,
                    headers,
                    body,
                });
            }
        };

        let mfa = match parsed.mfa {
            Some(m) if !m.ticket.is_empty() => m,
            _ => {
                error!("401 mfa challenge missing ticket");
                return Ok(ApiResponse {
                    status,
                    headers,
                    body,
                });
            }
        };

        let Some(fresh_token) = self.finish_mfa(cached.as_deref(), &mfa).await? else {
            return Ok(ApiResponse {
                status,
                headers,
                body,
            });
        };

        let retry = build_req(&self.http, Some(&fresh_token)).send().await?;
        let retry_status = retry.status().as_u16();
        if (200..300).contains(&retry_status) {
            return Ok(ApiResponse {
                status: retry_status,
                headers: HeaderMap::new(),
                body: String::new(),
            });
        }
        let retry_headers = retry.headers().clone();
        let retry_body = retry.text().await.unwrap_or_default();

        Ok(ApiResponse {
            status: retry_status,
            headers: retry_headers,
            body: retry_body,
        })
    }

    async fn finish_mfa(
        &self,
        failed_cached: Option<&str>,
        mfa: &MfaRequest,
    ) -> Result<Option<String>> {
        // serialize /mfa/finish to avoid concurrent ticket races
        let _lock = self.mfa_mutex.lock().await;

        if let Some(current) = self.cached_mfa()
            && failed_cached != Some(current.as_str())
        {
            return Ok(Some(current));
        }
        self.invalidate_mfa();

        let methods: Vec<&str> = mfa.methods.iter().map(|m| m.kind.as_str()).collect();
        let (mfa_type, mfa_data) = match select_mfa_method(
            &methods,
            self.totp_key.as_ref(),
            self.password.as_deref(),
        ) {
            Some(pair) => pair,
            None => {
                warn!(
                    "mfa required (methods={methods:?}), but neither totp_secret nor password is configured"
                );
                return Ok(None);
            }
        };

        debug!("completing mfa challenge with {mfa_type}");

        let payload = json!({
            "ticket": mfa.ticket,
            "mfa_type": mfa_type,
            "data": mfa_data
        });

        let resp = self
            .http
            .post("https://discord.com/api/v9/mfa/finish")
            .header("Content-Type", "application/json")
            .header("Origin", ORIGIN)
            .body(payload.to_string())
            .send()
            .await?;

        let status = resp.status();
        if !status.is_success() {
            let err_body = resp.text().await.unwrap_or_default();
            error!("/mfa/finish failed: status={status} body={err_body}");
            if mfa_type == "password" && err_body.contains("60008") {
                warn!("discord rejected password mfa with 60008; configure totp_secret instead");
            }
            return Ok(None);
        }

        let finish = match resp.json::<MfaFinishResponse>().await {
            Ok(b) if !b.token.is_empty() => b,
            _ => {
                error!("/mfa/finish response missing token");
                return Ok(None);
            }
        };

        self.set_mfa(finish.token.clone());
        debug!("cached mfa token for {}s", MFA_CACHE_TTL.as_secs());
        Ok(Some(finish.token))
    }
}

pub fn select_mfa_method(
    methods: &[&str],
    totp_key: Option<&TotpKey>,
    password: Option<&str>,
) -> Option<(&'static str, String)> {
    let offers_totp = methods.contains(&"totp");
    let offers_password = methods.contains(&"password");
    let pwd = password.filter(|p| !p.trim().is_empty());

    if let Some(key) = totp_key.filter(|_| offers_totp || methods.is_empty()) {
        Some(("totp", key.generate()))
    } else if let Some(p) = pwd.filter(|_| offers_password || !offers_totp) {
        Some(("password", p.to_string()))
    } else if let Some(key) = totp_key {
        Some(("totp", key.generate()))
    } else {
        pwd.map(|p| ("password", p.to_string()))
    }
}

pub fn snowflake_created_at_ms(user_id: u64) -> u64 {
    (user_id >> 22) + DISCORD_EPOCH_MS
}

pub fn snowflake_age_days(user_id: u64, now_ms: u64) -> u64 {
    let created = snowflake_created_at_ms(user_id);
    now_ms.saturating_sub(created) / MS_PER_DAY
}

pub fn extract_user_id_from_token(token: &str) -> Option<u64> {
    let first = token.trim().split('.').next()?;
    if first.is_empty() || first.eq_ignore_ascii_case("mfa") {
        return None;
    }
    let decoded = base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(first.trim_end_matches('='))
        .or_else(|_| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(first.trim_end_matches('='))
        })
        .ok()?;
    std::str::from_utf8(&decoded).ok()?.parse::<u64>().ok()
}

pub fn warn_if_young_account(user_id: u64) {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let age_days = snowflake_age_days(user_id, now_ms);
    if age_days < MIN_ACCOUNT_AGE_DAYS {
        warn!(
            "account {user_id} is only {age_days} days old (< {MIN_ACCOUNT_AGE_DAYS} days / 3 months); young accounts carry higher discord anti-abuse risk"
        );
    }
}
