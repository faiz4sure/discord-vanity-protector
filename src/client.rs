// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 Faiz

use crate::identity::WebIdentity;
use anyhow::Result;
use std::borrow::Cow;
use wreq::{
    Client, IntoEmulation,
    header::{HeaderMap, HeaderName, HeaderValue, OrigHeaderMap},
    tls::AlpnProtocol,
};
use wreq_util::{Emulation as UtilEmulation, Platform, Profile};

pub fn create_http_client(identity: &WebIdentity, token: Option<&str>) -> Result<Client> {
    let emulation = UtilEmulation::builder()
        .profile(Profile::Chrome157)
        .platform(Platform::Windows)
        .headers(false)
        .build();

    let mut headers = HeaderMap::new();
    let default_pairs: [(&'static str, HeaderValue); 16] = [
        (
            "sec-ch-ua-platform",
            HeaderValue::from_static("\"Windows\""),
        ),
        (
            "x-debug-options",
            HeaderValue::from_static("bugReporterEnabled"),
        ),
        ("sec-ch-ua", HeaderValue::from_static(identity.sec_ch_ua)),
        ("sec-ch-ua-mobile", HeaderValue::from_static("?0")),
        ("x-discord-locale", HeaderValue::from_static("en-US")),
        (
            "x-super-properties",
            HeaderValue::from_str(&identity.encoded_super_properties)?,
        ),
        ("user-agent", HeaderValue::from_static(identity.user_agent)),
        ("accept", HeaderValue::from_static("*/*")),
        ("x-discord-timezone", HeaderValue::from_static("UTC")),
        ("sec-fetch-site", HeaderValue::from_static("same-origin")),
        ("sec-fetch-mode", HeaderValue::from_static("cors")),
        ("sec-fetch-dest", HeaderValue::from_static("empty")),
        (
            "referer",
            HeaderValue::from_static("https://discord.com/channels/@me"),
        ),
        (
            "accept-encoding",
            HeaderValue::from_static("gzip, deflate, br, zstd"),
        ),
        (
            "accept-language",
            HeaderValue::from_static("en-US,en;q=0.9"),
        ),
        ("priority", HeaderValue::from_static("u=1, i")),
    ];

    for (name, val) in default_pairs {
        headers.insert(HeaderName::from_static(name), val);
    }

    if let Some(t) = token.filter(|t| !t.is_empty()) {
        headers.insert("authorization", HeaderValue::from_str(t)?);
    }

    // chrome fetch header order; origin and content-type are set per mutating request
    let mut orig_headers = OrigHeaderMap::new();
    for name in [
        "sec-ch-ua-platform",
        "authorization",
        "x-debug-options",
        "sec-ch-ua",
        "sec-ch-ua-mobile",
        "x-discord-locale",
        "x-super-properties",
        "user-agent",
        "accept",
        "x-discord-timezone",
        "content-type",
        "origin",
        "sec-fetch-site",
        "sec-fetch-mode",
        "sec-fetch-dest",
        "referer",
        "accept-encoding",
        "accept-language",
        "priority",
    ] {
        orig_headers.insert(name);
    }

    let client = Client::builder()
        .emulation(emulation)
        .cookie_store(true)
        .default_headers(headers)
        .orig_headers(orig_headers)
        .build()?;

    Ok(client)
}

pub fn create_ws_client(identity: &WebIdentity) -> Result<Client> {
    let mut base = UtilEmulation::builder()
        .profile(Profile::Chrome157)
        .platform(Platform::Windows)
        .headers(false)
        .http2(false)
        .build()
        .into_emulation();

    // websocket upgrade requires http/1.1 alpn without h2 alps
    if let Some(tls) = base.tls_options.as_mut() {
        tls.alpn_protocols = Some(Cow::Borrowed(&[AlpnProtocol::HTTP1]));
        tls.alps_protocols = None;
    }

    let mut headers = HeaderMap::new();
    for (name, val) in [
        ("pragma", HeaderValue::from_static("no-cache")),
        ("cache-control", HeaderValue::from_static("no-cache")),
        ("user-agent", HeaderValue::from_static(identity.user_agent)),
        ("origin", HeaderValue::from_static("https://discord.com")),
        (
            "accept-encoding",
            HeaderValue::from_static("gzip, deflate, br, zstd"),
        ),
        (
            "accept-language",
            HeaderValue::from_static("en-US,en;q=0.9"),
        ),
    ] {
        headers.insert(HeaderName::from_static(name), val);
    }

    // chrome websocket upgrade header order including auto-injected handshake headers
    let mut orig_headers = OrigHeaderMap::new();
    for name in [
        "Host",
        "Connection",
        "Pragma",
        "Cache-Control",
        "User-Agent",
        "Upgrade",
        "Origin",
        "Sec-WebSocket-Version",
        "Accept-Encoding",
        "Accept-Language",
        "Sec-WebSocket-Key",
    ] {
        orig_headers.insert(name);
    }

    base.headers = headers;
    base.orig_headers = orig_headers;

    let client = Client::builder().emulation(base).build()?;

    Ok(client)
}
