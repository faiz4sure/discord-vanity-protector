// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 Faiz

use crate::config::ClientOs;
use crate::identity::{WebIdentity, user_agent_for_os};
pub use crate::net::cookies::CookieJar;
use crate::net::{HttpClient, TransportMode, WsClient, profile};
use anyhow::Result;
use rama::http::{HeaderName, HeaderValue};
use std::sync::Arc;

pub fn create_http_client(
    identity: &WebIdentity,
    token: Option<&str>,
    cookies: Arc<CookieJar>,
) -> Result<HttpClient> {
    let stack = profile::build_http_stack(TransportMode::LiveDualStack, identity.os)?;

    let mut headers: Vec<(HeaderName, HeaderValue)> = vec![
        (
            HeaderName::from_static("sec-ch-ua-platform"),
            HeaderValue::from_static(identity.sec_ch_ua_platform),
        ),
        (
            HeaderName::from_static("x-debug-options"),
            HeaderValue::from_static("bugReporterEnabled"),
        ),
        (
            HeaderName::from_static("sec-ch-ua"),
            HeaderValue::from_str(&identity.sec_ch_ua)?,
        ),
        (
            HeaderName::from_static("sec-ch-ua-mobile"),
            HeaderValue::from_static("?0"),
        ),
        (
            HeaderName::from_static("x-discord-locale"),
            HeaderValue::from_static("en-US"),
        ),
        (
            HeaderName::from_static("x-super-properties"),
            HeaderValue::from_str(&identity.encoded_super_properties)?,
        ),
        (
            HeaderName::from_static("user-agent"),
            HeaderValue::from_str(&identity.user_agent)?,
        ),
        (
            HeaderName::from_static("accept"),
            HeaderValue::from_static("*/*"),
        ),
        (
            HeaderName::from_static("x-discord-timezone"),
            HeaderValue::from_static("UTC"),
        ),
        (
            HeaderName::from_static("sec-fetch-site"),
            HeaderValue::from_static("same-origin"),
        ),
        (
            HeaderName::from_static("sec-fetch-mode"),
            HeaderValue::from_static("cors"),
        ),
        (
            HeaderName::from_static("sec-fetch-dest"),
            HeaderValue::from_static("empty"),
        ),
        (
            HeaderName::from_static("referer"),
            HeaderValue::from_static("https://discord.com/channels/@me"),
        ),
        (
            HeaderName::from_static("accept-encoding"),
            HeaderValue::from_static("gzip, deflate, br, zstd"),
        ),
        (
            HeaderName::from_static("accept-language"),
            HeaderValue::from_static("en-US,en;q=0.9"),
        ),
        (
            HeaderName::from_static("priority"),
            HeaderValue::from_static("u=1, i"),
        ),
    ];

    if let Some(t) = token.filter(|t| !t.is_empty()) {
        headers.push((
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(t)?,
        ));
    }

    Ok(HttpClient::new(
        stack,
        headers,
        Some(cookies),
        HttpClient::default_timeout(),
        true,
    )
    .with_http3(true))
}

// minimal headers without x-super-properties so /auth/handoff never triggers browser-binding checks
pub fn create_minimal_http_client(
    os: ClientOs,
    token: &str,
    cookies: Arc<CookieJar>,
) -> Result<HttpClient> {
    let stack = profile::build_http_stack(TransportMode::LiveDualStack, os)?;
    let headers = vec![
        (
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(token)?,
        ),
        (
            HeaderName::from_static("user-agent"),
            HeaderValue::from_str(&user_agent_for_os(os))?,
        ),
        (
            HeaderName::from_static("accept"),
            HeaderValue::from_static("*/*"),
        ),
        (
            HeaderName::from_static("accept-language"),
            HeaderValue::from_static("en-US,en;q=0.9"),
        ),
        (
            HeaderName::from_static("x-discord-locale"),
            HeaderValue::from_static("en-US"),
        ),
        (
            HeaderName::from_static("x-debug-options"),
            HeaderValue::from_static("bugReporterEnabled"),
        ),
    ];

    Ok(HttpClient::new(
        stack,
        headers,
        Some(cookies),
        HttpClient::default_timeout(),
        false,
    )
    .with_http3(true))
}

pub fn create_ws_client(identity: &WebIdentity) -> Result<WsClient> {
    let stack = profile::build_ws_stack(TransportMode::LiveDualStack, identity.os)?;

    let headers = vec![
        (
            HeaderName::from_static("pragma"),
            HeaderValue::from_static("no-cache"),
        ),
        (
            HeaderName::from_static("cache-control"),
            HeaderValue::from_static("no-cache"),
        ),
        (
            HeaderName::from_static("user-agent"),
            HeaderValue::from_str(&identity.user_agent)?,
        ),
        (
            HeaderName::from_static("origin"),
            HeaderValue::from_static("https://discord.com"),
        ),
        (
            HeaderName::from_static("accept-encoding"),
            HeaderValue::from_static("gzip, deflate, br, zstd"),
        ),
        (
            HeaderName::from_static("accept-language"),
            HeaderValue::from_static("en-US,en;q=0.9"),
        ),
    ];

    Ok(WsClient::new(stack, headers))
}
