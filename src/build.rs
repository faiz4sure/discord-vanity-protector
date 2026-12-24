// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 Faiz

use crate::config::ClientOs;
use crate::net::{HttpClient, TransportMode, profile};
use anyhow::Result;
use serde::Deserialize;
use std::time::Duration;
use tracing::debug;

// fallback constants matching rama-ua 0.5.0 embedded desktop chrome profiles (windows 158, linux 152)
pub const CHROME_VERSION: &str = "158.0.0.0";
pub const CHROME_VERSION_LINUX: &str = "152.0.0.0";
pub const WEB_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36";
pub const WEB_USER_AGENT_LINUX: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/152.0.0.0 Safari/537.36";
pub const WEB_SEC_CH_UA: &str =
    r#""Chromium";v="158", "Not.A/Brand";v="24", "Google Chrome";v="158""#;
pub const WEB_SEC_CH_UA_LINUX: &str =
    r#""Chromium";v="152", "Not?A_Brand";v="24", "Google Chrome";v="152""#;

// matches chromium components/embedder_support/user_agent_utils.cc GenerateBrandVersionList
pub fn sec_ch_ua_for_version(major: u32) -> String {
    const GREASE_CHARS: [&str; 11] = [" ", "(", ":", "-", ".", "/", ")", ";", "=", "?", "_"];
    const GREASE_VERS: [&str; 3] = ["8", "99", "24"];
    let v = major as usize;
    let grease = format!(
        "\"Not{}A{}Brand\";v=\"{}\"",
        GREASE_CHARS[v % 11],
        GREASE_CHARS[(v + 1) % 11],
        GREASE_VERS[v % 3]
    );
    let chromium = format!("\"Chromium\";v=\"{major}\"");
    let chrome = format!("\"Google Chrome\";v=\"{major}\"");
    match v % 6 {
        0 => format!("{grease}, {chromium}, {chrome}"),
        1 => format!("{grease}, {chrome}, {chromium}"),
        2 => format!("{chromium}, {grease}, {chrome}"),
        3 => format!("{chromium}, {chrome}, {grease}"),
        4 => format!("{chrome}, {grease}, {chromium}"),
        _ => format!("{chrome}, {chromium}, {grease}"),
    }
}

pub fn chrome_profile_metadata(os: ClientOs) -> (String, String, String) {
    if let Some((major, ua)) = profile::active_chrome_info(os) {
        return (format!("{major}.0.0.0"), ua, sec_ch_ua_for_version(major));
    }
    match os {
        ClientOs::Windows => (
            CHROME_VERSION.to_string(),
            WEB_USER_AGENT.to_string(),
            WEB_SEC_CH_UA.to_string(),
        ),
        ClientOs::Linux => (
            CHROME_VERSION_LINUX.to_string(),
            WEB_USER_AGENT_LINUX.to_string(),
            WEB_SEC_CH_UA_LINUX.to_string(),
        ),
    }
}

pub fn chrome_version_for_os(os: ClientOs) -> String {
    chrome_profile_metadata(os).0
}

#[derive(Debug, Clone)]
pub struct WebBuild {
    pub client_build_number: u32,
}

impl Default for WebBuild {
    fn default() -> Self {
        Self {
            client_build_number: 700817,
        }
    }
}

#[derive(Deserialize)]
struct CordApiWebResponse {
    client: Option<CordApiClient>,
}

#[derive(Deserialize)]
struct CordApiClient {
    build_number: u32,
}

pub async fn fetch_web_build(os: ClientOs) -> WebBuild {
    let Ok(stack) = profile::build_http_stack(TransportMode::LiveDualStack, os) else {
        return WebBuild::default();
    };
    let ua = chrome_profile_metadata(os).1;
    let Ok(ua_val) = rama::http::HeaderValue::from_str(&ua) else {
        return WebBuild::default();
    };
    let headers = vec![
        (rama::http::HeaderName::from_static("user-agent"), ua_val),
        (
            rama::http::HeaderName::from_static("accept-encoding"),
            rama::http::HeaderValue::from_static("gzip, deflate, br, zstd"),
        ),
    ];
    let client = HttpClient::new(stack, headers, None, Duration::from_secs(3), false);

    if let Ok(build_number) = fetch_cordapi_web(&client).await {
        debug!("resolved web build number from cordapi: {build_number}");
        return WebBuild {
            client_build_number: build_number,
        };
    }

    if let Ok(build_number) = scrape_build_number(&client).await {
        debug!("scraped live web build number from discord.com/app: {build_number}");
        return WebBuild {
            client_build_number: build_number,
        };
    }

    debug!("failed to fetch live web build number, using default");
    WebBuild::default()
}

async fn fetch_cordapi_web(client: &HttpClient) -> Result<u32> {
    let resp: CordApiWebResponse = client
        .get("https://cordapi.dolfi.es/api/v2/properties/web")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;

    resp.client
        .map(|c| c.build_number)
        .filter(|&n| n > 0)
        .ok_or_else(|| anyhow::anyhow!("cordapi /web response missing client.build_number"))
}

async fn scrape_build_number(client: &HttpClient) -> Result<u32> {
    let html = client
        .get("https://discord.com/app")
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;

    extract_build_number(&html)
        .ok_or_else(|| anyhow::anyhow!("BUILD_NUMBER not found in discord.com/app"))
}

fn extract_build_number(html: &str) -> Option<u32> {
    let (_, rest) = html.split_once("\"BUILD_NUMBER\":")?;
    let trimmed = rest.trim_start().strip_prefix('"')?;
    let digits = trimmed.split('"').next()?;
    digits.parse().ok()
}
