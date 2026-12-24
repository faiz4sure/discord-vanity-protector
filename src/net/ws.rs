// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 Faiz

use crate::net::profile::EmulatedWsStack;
use anyhow::{Context, Result};
use rama::extensions::{Extensions, ExtensionsRef};
use rama::http::conn::{Http1ClientContextParams, TargetHttpVersion};
pub use rama::http::ws::Message;
pub use rama::http::ws::handshake::client::ClientWebSocket;
use rama::http::ws::handshake::client::HttpClientWebSocketExt;
pub use rama::http::ws::protocol::frame::CloseFrame;
pub use rama::http::ws::protocol::frame::coding::CloseCode;
use rama::http::ws::protocol::{PerMessageDeflateConfig, WebSocketConfig};
use rama::http::{Body, HeaderMap, HeaderName, HeaderValue, Method, Request, Version};
use rama::ua::profile::model::runtime_hints::RequestInitiator;
use std::time::Duration;
use url::Url;

const WS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const WS_READ_BUFFER_SIZE: usize = 15 * 1024 * 1024;
const WS_MAX_MESSAGE_SIZE: usize = 64 * 1024 * 1024;
const WS_MAX_FRAME_SIZE: usize = 16 * 1024 * 1024;

// chrome desktop http/1.1 websocket upgrade header sequence
const CHROME_WS_HEADER_ORDER: &[&str] = &[
    "host",
    "connection",
    "pragma",
    "cache-control",
    "user-agent",
    "upgrade",
    "origin",
    "sec-websocket-version",
    "accept-encoding",
    "accept-language",
];

#[derive(Clone)]
pub struct WsClient {
    stack: EmulatedWsStack,
    headers: Vec<(HeaderName, HeaderValue)>,
}

impl WsClient {
    pub fn new(stack: EmulatedWsStack, headers: Vec<(HeaderName, HeaderValue)>) -> Self {
        Self { stack, headers }
    }

    pub async fn connect(&self, url_str: &str) -> Result<ClientWebSocket> {
        let parsed = Url::parse(url_str).with_context(|| format!("invalid ws url: {url_str}"))?;
        let url_owned = parsed.to_string();
        connect_inner(self.stack.clone(), self.headers.clone(), url_owned).await
    }
}

fn build_ws_request(url: &str, headers: Vec<(HeaderName, HeaderValue)>) -> Result<Request<Body>> {
    let mut merged = headers;
    if let Ok(parsed) = Url::parse(url)
        && let Some(host) = parsed.host_str()
    {
        let host_hdr = match parsed.port() {
            Some(p) => format!("{host}:{p}"),
            None => host.to_string(),
        };
        if let Ok(val) = HeaderValue::from_str(&host_hdr) {
            merged.retain(|(k, _)| k.as_str() != "host");
            merged.push((HeaderName::from_static("host"), val));
        }
    }
    merged.push((
        HeaderName::from_static("connection"),
        HeaderValue::from_static("Upgrade"),
    ));
    merged.push((
        HeaderName::from_static("upgrade"),
        HeaderValue::from_static("websocket"),
    ));
    merged.push((
        HeaderName::from_static("sec-websocket-version"),
        HeaderValue::from_static("13"),
    ));

    let mut map = HeaderMap::with_capacity(merged.len());
    for slot in CHROME_WS_HEADER_ORDER {
        while let Some(pos) = merged.iter().position(|(k, _)| k.as_str() == *slot) {
            let (k, v) = merged.remove(pos);
            map.append(k, v);
        }
    }
    for (k, v) in merged {
        map.append(k, v);
    }

    let mut builder = Request::builder()
        .method(Method::GET)
        .uri(url)
        .version(Version::HTTP_11);
    if let Some(h) = builder.headers_mut() {
        *h = map;
    }
    let req = builder
        .body(Body::empty())
        .context("failed to build websocket upgrade request")?;
    // websocket_with_request leaves target_version unset for h1, so pin http/1.1 for alpn
    req.extensions().insert(TargetHttpVersion(Version::HTTP_11));
    // captured rama profiles only record http/1.1 get under the ws initiator flow
    req.extensions().insert(RequestInitiator::Ws);
    // chrome emits title-case http/1.1 header names on websocket upgrades
    req.extensions().insert(Http1ClientContextParams {
        title_header_case: true,
    });
    Ok(req)
}

async fn connect_inner(
    stack: EmulatedWsStack,
    headers: Vec<(HeaderName, HeaderValue)>,
    url_owned: String,
) -> Result<ClientWebSocket> {
    let req = build_ws_request(&url_owned, headers)?;
    let builder = stack.websocket_with_request(req);

    // set buffer/size limits before deflate so deflate layers onto the custom config
    let cfg = WebSocketConfig::default()
        .with_read_buffer_size(WS_READ_BUFFER_SIZE)
        .with_max_message_size(WS_MAX_MESSAGE_SIZE)
        .with_max_frame_size(WS_MAX_FRAME_SIZE);

    let builder = builder
        .with_config(cfg)
        .with_per_message_deflate_with_config(PerMessageDeflateConfig {
            client_max_window_bits: Some(0),
            ..Default::default()
        });

    let deadline = tokio::time::Instant::now() + WS_HANDSHAKE_TIMEOUT;
    let negotiated =
        tokio::time::timeout_at(deadline, builder.initiate_handshake(Extensions::new()))
            .await
            .map_err(|_| anyhow::anyhow!("websocket handshake timed out"))?
            .map_err(|e| anyhow::anyhow!("websocket handshake failed: {e}"))?;

    let ws = tokio::time::timeout_at(deadline, negotiated.complete())
        .await
        .map_err(|_| anyhow::anyhow!("websocket handshake timed out"))?
        .map_err(|e| anyhow::anyhow!("websocket handshake failed: {e}"))?;

    Ok(ws)
}
