// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 Faiz

use anyhow::Result;
use serde::Deserialize;
use std::time::Duration;
use tracing::debug;
use wreq_util::{Emulation as UtilEmulation, Platform, Profile};

pub const CHROME_VERSION: &str = "157.0.0.0";
pub const WEB_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/157.0.0.0 Safari/537.36";
pub const WEB_SEC_CH_UA: &str =
    r#""Not-A.Brand";v="99", "Google Chrome";v="157", "Chromium";v="157""#;

#[derive(Debug, Clone)]
pub struct WebBuild {
    pub client_build_number: u32,
}

impl Default for WebBuild {
    fn default() -> Self {
        Self {
            client_build_number: 692354,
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

pub async fn fetch_web_build() -> WebBuild {
    let emulation = UtilEmulation::builder()
        .profile(Profile::Chrome157)
        .platform(Platform::Windows)
        .build();
    let Ok(client) = wreq::Client::builder()
        .emulation(emulation)
        .timeout(Duration::from_secs(3))
        .build()
    else {
        return WebBuild::default();
    };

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

async fn fetch_cordapi_web(client: &wreq::Client) -> Result<u32> {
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

async fn scrape_build_number(client: &wreq::Client) -> Result<u32> {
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
