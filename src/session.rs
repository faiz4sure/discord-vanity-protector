// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 Faiz

use crate::client::{self, CookieJar};
use crate::config::ClientOs;
use crate::identity::WebIdentity;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{info, warn};
use uuid::Uuid;

const HANDOFF_URL: &str = "https://discord.com/api/v9/auth/handoff";
const HANDOFF_EXCHANGE_URL: &str = "https://discord.com/api/v9/auth/handoff/exchange";
const MAX_ERR_BODY_CHARS: usize = 256;
static SESSION_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredSession {
    key: String,
    os: String,
    token: String,
    updated_at_unix: u64,
}

#[derive(Debug, Clone)]
pub struct ResolvedToken {
    pub token: String,
    pub from_cache: bool,
}

#[derive(Deserialize)]
struct HandoffResponse {
    handoff_token: String,
}

#[derive(Deserialize)]
struct ExchangeResponse {
    token: String,
}

pub struct SessionStore {
    path: PathBuf,
    entry: Mutex<Option<StoredSession>>,
    rehandoff_used: AtomicBool,
}

impl SessionStore {
    pub fn load(path: PathBuf) -> Arc<Self> {
        let entry = match fs::read_to_string(&path) {
            Ok(raw) => serde_json::from_str(&raw).map(Some).unwrap_or_else(|e| {
                warn!(
                    "failed to parse {}: {e}; starting with empty session store",
                    path.display()
                );
                None
            }),
            Err(_) => None,
        };
        Arc::new(Self {
            path,
            entry: Mutex::new(entry),
            rehandoff_used: AtomicBool::new(false),
        })
    }

    pub fn in_memory() -> Arc<Self> {
        Arc::new(Self {
            path: PathBuf::new(),
            entry: Mutex::new(None),
            rehandoff_used: AtomicBool::new(false),
        })
    }

    pub fn get_cached(&self, config_token: &str, os: ClientOs) -> Option<String> {
        let key = session_key(config_token, os);
        let guard = self.entry.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.as_ref()?;
        if entry.key != key || entry.os != os.as_str() || entry.token.trim().is_empty() {
            return None;
        }
        Some(entry.token.clone())
    }

    pub fn store(&self, config_token: &str, os: ClientOs, chrome_token: &str) -> Result<()> {
        let entry = StoredSession {
            key: session_key(config_token, os),
            os: os.as_str().to_string(),
            token: chrome_token.trim().to_string(),
            updated_at_unix: now_unix_secs(),
        };
        let mut guard = self.entry.lock().unwrap_or_else(|e| e.into_inner());
        if !self.path.as_os_str().is_empty() {
            save_session(&self.path, &entry)?;
        }
        *guard = Some(entry);
        Ok(())
    }

    pub fn invalidate(&self) {
        let mut guard = self.entry.lock().unwrap_or_else(|e| e.into_inner());
        *guard = None;
        if !self.path.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.path);
        }
    }

    pub async fn resolve_token(
        &self,
        config_token: &str,
        handoff_enabled: bool,
        identity: &WebIdentity,
        cookies: &Arc<CookieJar>,
    ) -> Result<ResolvedToken> {
        if !handoff_enabled {
            return Ok(ResolvedToken {
                token: config_token.to_string(),
                from_cache: false,
            });
        }

        if let Some(cached) = self.get_cached(config_token, identity.os) {
            info!(
                "using cached handoff session for os={}",
                identity.os.as_str()
            );
            return Ok(ResolvedToken {
                token: cached,
                from_cache: true,
            });
        }

        let token = self
            .perform_handoff(config_token, identity, cookies)
            .await?;
        Ok(ResolvedToken {
            token,
            from_cache: false,
        })
    }

    // allows at most one re-handoff per process run
    pub async fn rehandoff_once(
        &self,
        config_token: &str,
        identity: &WebIdentity,
        cookies: &Arc<CookieJar>,
    ) -> Result<Option<String>> {
        if self.rehandoff_used.swap(true, Ordering::Relaxed) {
            warn!("re-handoff already attempted once; refusing to loop");
            return Ok(None);
        }

        self.invalidate();
        warn!(
            "cached handoff token rejected; performing single re-handoff (os={})",
            identity.os.as_str()
        );
        let token = self
            .perform_handoff(config_token, identity, cookies)
            .await?;
        Ok(Some(token))
    }

    async fn perform_handoff(
        &self,
        config_token: &str,
        identity: &WebIdentity,
        cookies: &Arc<CookieJar>,
    ) -> Result<String> {
        let chrome_token = execute_handoff(config_token, identity, cookies).await?;
        if let Err(e) = self.store(config_token, identity.os, &chrome_token) {
            warn!(
                "failed to persist handed-off session to {}: {e}",
                self.path.display()
            );
        }
        Ok(chrome_token)
    }
}

async fn execute_handoff(
    source_token: &str,
    identity: &WebIdentity,
    cookies: &Arc<CookieJar>,
) -> Result<String> {
    let handoff_key = Uuid::new_v4().to_string();
    info!(
        "starting auth handoff for Chrome / {}",
        identity.os.as_str()
    );

    // step 1: minimal headers with no x-super-properties
    let minimal =
        client::create_minimal_http_client(identity.os, source_token, Arc::clone(cookies))
            .context("failed to build minimal handoff client")?;
    let step1_resp = minimal
        .post(HANDOFF_URL)
        .header("content-type", "application/json")
        .body(handoff_request_body(&handoff_key))
        .send()
        .await
        .context("/auth/handoff request failed")?;

    let step1_status = step1_resp.status().as_u16();
    let step1_body = step1_resp.text().await.unwrap_or_default();
    if !(200..300).contains(&step1_status) {
        bail!(
            "/auth/handoff failed (status={step1_status}): {}",
            truncate_err_body(&step1_body)
        );
    }
    let handoff_token =
        parse_handoff_token(&step1_body).context("invalid /auth/handoff response")?;

    // step 2: exchange immediately with full chrome + configured os headers and no authorization
    let exchange_client = client::create_http_client(identity, None, Arc::clone(cookies))
        .context("failed to build chrome exchange client")?;
    let step2_resp = exchange_client
        .post(HANDOFF_EXCHANGE_URL)
        .header("content-type", "application/json")
        .body(exchange_request_body(&handoff_key, &handoff_token))
        .send()
        .await
        .context("/auth/handoff/exchange request failed")?;

    let step2_status = step2_resp.status().as_u16();
    let step2_body = step2_resp.text().await.unwrap_or_default();
    if !(200..300).contains(&step2_status) {
        bail!(
            "/auth/handoff/exchange failed (status={step2_status}): {}",
            truncate_err_body(&step2_body)
        );
    }
    let new_token =
        parse_exchange_token(&step2_body).context("invalid /auth/handoff/exchange response")?;

    info!("auth handoff complete (Chrome / {})", identity.os.as_str());
    Ok(new_token)
}

pub fn handoff_request_body(key: &str) -> String {
    json!({ "key": key }).to_string()
}

pub fn exchange_request_body(key: &str, handoff_token: &str) -> String {
    json!({
        "key": key,
        "handoff_token": handoff_token,
    })
    .to_string()
}

fn parse_handoff_token(body: &str) -> Result<String> {
    let parsed: HandoffResponse = serde_json::from_str(body)?;
    if parsed.handoff_token.trim().is_empty() {
        bail!("missing handoff_token");
    }
    Ok(parsed.handoff_token)
}

fn parse_exchange_token(body: &str) -> Result<String> {
    let parsed: ExchangeResponse = serde_json::from_str(body)?;
    if parsed.token.trim().is_empty() {
        bail!("missing exchanged token");
    }
    Ok(parsed.token)
}

// domain-separated double fnv-1a 64-bit hash so raw config tokens are never stored as keys
pub fn session_key(config_token: &str, os: ClientOs) -> String {
    let h1 = fnv1a_64(0xcbf2_9ce4_8422_2325, os.as_str(), config_token.trim());
    let h2 = fnv1a_64(0x9e37_79b9_7f4a_7c15, os.as_str(), config_token.trim());
    format!("{h1:016x}{h2:016x}")
}

fn fnv1a_64(seed: u64, os: &str, token: &str) -> u64 {
    let mut hash = seed;
    for b in os
        .as_bytes()
        .iter()
        .chain([0u8].iter())
        .chain(token.as_bytes())
    {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn truncate_err_body(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.chars().count() <= MAX_ERR_BODY_CHARS {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(MAX_ERR_BODY_CHARS).collect();
    out.push_str("...");
    out
}

fn save_session(path: &Path, entry: &StoredSession) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let seq = SESSION_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(format!(".{}.{seq}.tmp", std::process::id()));
    let tmp_path = PathBuf::from(tmp_os);
    let serialized = serde_json::to_string_pretty(entry)?;
    let write_res = (|| -> Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(serialized.as_bytes())?;
        file.sync_all()?;
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}
