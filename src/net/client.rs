// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 Faiz

use crate::net::cookies::CookieJar;
use crate::net::profile::EmulatedHttpStack;
use anyhow::{Context, Result, bail};
use bytes::Bytes;
use rama::Service;
use rama::extensions::ExtensionsRef;
use rama::http::body::util::BodyExt;
use rama::http::conn::TargetHttpVersion;
use rama::http::proto::h2::{PseudoHeader, PseudoHeaderOrder};
use rama::http::{Body, HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, Version};
use serde::de::DeserializeOwned;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::debug;
use url::Url;

const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const H3_ATTEMPT_MAX_TIMEOUT: Duration = Duration::from_secs(5);
const H3_COOLDOWN_STEPS: [Duration; 3] = [
    Duration::from_secs(15),
    Duration::from_secs(60),
    Duration::from_secs(300),
];
const MAX_H3_COOLDOWN_ORIGINS: usize = 32;

#[derive(Debug, Clone, Copy)]
struct H3Cooldown {
    until: Instant,
    failures: u32,
}

pub const CHROME_FETCH_HEADER_ORDER: &[&str] = &[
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
    "x-discord-mfa-authorization",
    "x-audit-log-reason",
    "content-type",
    "origin",
    "sec-fetch-site",
    "sec-fetch-mode",
    "sec-fetch-dest",
    "referer",
    "accept-encoding",
    "accept-language",
    "cookie",
    "priority",
];

#[derive(Clone)]
pub struct HttpClient {
    stack: EmulatedHttpStack,
    default_headers: Vec<(HeaderName, HeaderValue)>,
    cookies: Option<Arc<CookieJar>>,
    timeout: Duration,
    ordered_fetch_headers: bool,
    prefer_http3: bool,
    h3_cooldowns: Arc<Mutex<HashMap<String, H3Cooldown>>>,
}

impl HttpClient {
    pub fn new(
        stack: EmulatedHttpStack,
        default_headers: Vec<(HeaderName, HeaderValue)>,
        cookies: Option<Arc<CookieJar>>,
        timeout: Duration,
        ordered_fetch_headers: bool,
    ) -> Self {
        Self {
            stack,
            default_headers,
            cookies,
            timeout,
            ordered_fetch_headers,
            prefer_http3: false,
            h3_cooldowns: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn plain(stack: EmulatedHttpStack, timeout: Duration) -> Self {
        Self::new(stack, Vec::new(), None, timeout, false)
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_http3(mut self, enabled: bool) -> Self {
        self.prefer_http3 = enabled;
        self
    }

    pub fn default_timeout() -> Duration {
        DEFAULT_REQUEST_TIMEOUT
    }

    fn origin_key(url: &Url) -> String {
        let host = url.host_str().unwrap_or("");
        let port = url.port_or_known_default().unwrap_or(443);
        format!("{}://{host}:{port}", url.scheme())
    }

    fn should_try_h3(&self, url: &Url) -> bool {
        if !self.prefer_http3 || url.scheme() != "https" {
            return false;
        }
        let origin = Self::origin_key(url);
        let guard = self.h3_cooldowns.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get(&origin)
            .is_none_or(|state| Instant::now() >= state.until)
    }

    fn mark_h3_succeeded(&self, url: &Url) {
        let origin = Self::origin_key(url);
        let mut guard = self.h3_cooldowns.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&origin);
    }

    fn mark_h3_failed(&self, url: &Url) {
        let origin = Self::origin_key(url);
        let now = Instant::now();
        let mut guard = self.h3_cooldowns.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MAX_H3_COOLDOWN_ORIGINS && !guard.contains_key(&origin) {
            guard.retain(|_, v| v.until > now);
            if guard.len() >= MAX_H3_COOLDOWN_ORIGINS
                && let Some(oldest) = guard
                    .iter()
                    .min_by_key(|(_, v)| v.until)
                    .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest);
            }
        }
        let failures = guard
            .get(&origin)
            .map_or(1, |prev| prev.failures.saturating_add(1));
        let step_idx = (failures.saturating_sub(1) as usize).min(H3_COOLDOWN_STEPS.len() - 1);
        guard.insert(
            origin,
            H3Cooldown {
                until: now + H3_COOLDOWN_STEPS[step_idx],
                failures,
            },
        );
    }

    pub fn get(&self, url: impl Into<String>) -> RequestBuilder<'_> {
        RequestBuilder::new(self, Method::GET, url.into())
    }

    pub fn post(&self, url: impl Into<String>) -> RequestBuilder<'_> {
        RequestBuilder::new(self, Method::POST, url.into())
    }

    pub fn patch(&self, url: impl Into<String>) -> RequestBuilder<'_> {
        RequestBuilder::new(self, Method::PATCH, url.into())
    }

    pub fn put(&self, url: impl Into<String>) -> RequestBuilder<'_> {
        RequestBuilder::new(self, Method::PUT, url.into())
    }

    pub fn delete(&self, url: impl Into<String>) -> RequestBuilder<'_> {
        RequestBuilder::new(self, Method::DELETE, url.into())
    }
}

pub struct RequestBuilder<'a> {
    client: &'a HttpClient,
    method: Method,
    url: String,
    extra_headers: Vec<(HeaderName, HeaderValue)>,
    body: Bytes,
}

impl<'a> RequestBuilder<'a> {
    fn new(client: &'a HttpClient, method: Method, url: String) -> Self {
        Self {
            client,
            method,
            url,
            extra_headers: Vec::new(),
            body: Bytes::new(),
        }
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        if let (Ok(k), Ok(v)) = (
            HeaderName::from_bytes(name.to_ascii_lowercase().as_bytes()),
            HeaderValue::from_str(value),
        ) {
            self.extra_headers.push((k, v));
        }
        self
    }

    pub fn body(mut self, body: impl Into<Bytes>) -> Self {
        self.body = body.into();
        self
    }

    fn build_request(
        method: &Method,
        url: &str,
        headers: &HeaderMap,
        body: &Bytes,
        ordered_fetch_headers: bool,
        target_version: Option<Version>,
    ) -> Result<Request<Body>> {
        let mut req_builder = Request::builder().method(method.clone()).uri(url);
        if let Some(h) = req_builder.headers_mut() {
            *h = headers.clone();
        }
        let req = req_builder
            .body(Body::from(body.clone()))
            .context("failed to build http request")?;

        if let Some(ver) = target_version {
            req.extensions().insert(TargetHttpVersion(ver));
        }
        if ordered_fetch_headers {
            req.extensions().insert(chrome_pseudo_header_order());
        }
        Ok(req)
    }

    pub async fn send(self) -> Result<HttpResponse> {
        let parsed_url =
            Url::parse(&self.url).with_context(|| format!("invalid request url: {}", self.url))?;

        let headers = build_ordered_headers(
            &self.client.default_headers,
            &self.extra_headers,
            self.client
                .cookies
                .as_ref()
                .and_then(|j| j.cookie_header_for_url(&parsed_url)),
            self.client.ordered_fetch_headers,
        );

        let deadline = tokio::time::Instant::now() + self.client.timeout;
        let try_h3 = self.client.should_try_h3(&parsed_url);

        let resp = if try_h3 {
            let h3_req = Self::build_request(
                &self.method,
                &self.url,
                &headers,
                &self.body,
                self.client.ordered_fetch_headers,
                Some(Version::HTTP_3),
            )?;
            let now = tokio::time::Instant::now();
            let h3_budget = deadline
                .saturating_duration_since(now)
                .min(H3_ATTEMPT_MAX_TIMEOUT);
            let h3_deadline = now + h3_budget;

            match tokio::time::timeout_at(h3_deadline, self.client.stack.serve(h3_req)).await {
                Ok(Ok(r)) => {
                    self.client.mark_h3_succeeded(&parsed_url);
                    r
                }
                Ok(Err(e)) => {
                    debug!(
                        "http/3 failed on {} ({e}); falling back to http/2",
                        self.url
                    );
                    self.client.mark_h3_failed(&parsed_url);
                    let h2_req = Self::build_request(
                        &self.method,
                        &self.url,
                        &headers,
                        &self.body,
                        self.client.ordered_fetch_headers,
                        Some(Version::HTTP_2),
                    )?;
                    tokio::time::timeout_at(deadline, self.client.stack.serve(h2_req))
                        .await
                        .map_err(|_| anyhow::anyhow!("http request timed out: {}", self.url))?
                        .map_err(|err| {
                            anyhow::anyhow!("http transport error on {}: {err}", self.url)
                        })?
                }
                Err(_) => {
                    debug!("http/3 timed out on {}; falling back to http/2", self.url);
                    self.client.mark_h3_failed(&parsed_url);
                    let h2_req = Self::build_request(
                        &self.method,
                        &self.url,
                        &headers,
                        &self.body,
                        self.client.ordered_fetch_headers,
                        Some(Version::HTTP_2),
                    )?;
                    tokio::time::timeout_at(deadline, self.client.stack.serve(h2_req))
                        .await
                        .map_err(|_| anyhow::anyhow!("http request timed out: {}", self.url))?
                        .map_err(|err| {
                            anyhow::anyhow!("http transport error on {}: {err}", self.url)
                        })?
                }
            }
        } else {
            let target = if self.client.prefer_http3 && parsed_url.scheme() == "https" {
                Some(Version::HTTP_2)
            } else {
                None
            };
            let req = Self::build_request(
                &self.method,
                &self.url,
                &headers,
                &self.body,
                self.client.ordered_fetch_headers,
                target,
            )?;
            tokio::time::timeout_at(deadline, self.client.stack.serve(req))
                .await
                .map_err(|_| anyhow::anyhow!("http request timed out: {}", self.url))?
                .map_err(|e| anyhow::anyhow!("http transport error on {}: {e}", self.url))?
        };

        let status = resp.status();
        let version = resp.version();
        let resp_headers = resp.headers().clone();

        if let Some(jar) = self.client.cookies.as_ref() {
            let set_cookies: Vec<String> = resp_headers
                .get_all("set-cookie")
                .iter()
                .filter_map(|v| v.to_str().ok().map(ToOwned::to_owned))
                .collect();
            if !set_cookies.is_empty() {
                jar.apply_set_cookies(&parsed_url, &set_cookies);
            }
        }

        let body_bytes = tokio::time::timeout_at(deadline, resp.into_body().collect())
            .await
            .map_err(|_| anyhow::anyhow!("http response body timed out: {}", self.url))?
            .map_err(|e| anyhow::anyhow!("failed to read response body: {e}"))?
            .to_bytes();

        Ok(HttpResponse {
            status,
            version,
            headers: resp_headers,
            body: body_bytes,
        })
    }
}

pub struct HttpResponse {
    status: StatusCode,
    version: Version,
    headers: HeaderMap,
    body: Bytes,
}

impl HttpResponse {
    pub fn status(&self) -> StatusCode {
        self.status
    }

    pub fn version(&self) -> Version {
        self.version
    }

    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    pub fn error_for_status(self) -> Result<Self> {
        if self.status.is_success() {
            Ok(self)
        } else {
            bail!("http status error: {}", self.status);
        }
    }

    pub fn bytes(&self) -> &Bytes {
        &self.body
    }

    pub async fn text(self) -> Result<String> {
        Ok(String::from_utf8_lossy(&self.body).into_owned())
    }

    pub async fn json<T: DeserializeOwned>(self) -> Result<T> {
        serde_json::from_slice(&self.body).context("failed to deserialize json response")
    }
}

fn chrome_pseudo_header_order() -> PseudoHeaderOrder {
    PseudoHeaderOrder::from_iter([
        PseudoHeader::Method,
        PseudoHeader::Authority,
        PseudoHeader::Scheme,
        PseudoHeader::Path,
    ])
}

fn build_ordered_headers(
    defaults: &[(HeaderName, HeaderValue)],
    extras: &[(HeaderName, HeaderValue)],
    cookie_header: Option<String>,
    ordered: bool,
) -> HeaderMap {
    let mut merged: Vec<(HeaderName, HeaderValue)> =
        Vec::with_capacity(defaults.len() + extras.len() + 1);

    for (k, v) in defaults {
        merged.push((k.clone(), v.clone()));
    }
    for (k, v) in extras {
        merged.retain(|(ek, _)| ek != k);
        merged.push((k.clone(), v.clone()));
    }
    if let Some(cookie) = cookie_header
        && let Ok(val) = HeaderValue::from_str(&cookie)
    {
        merged.retain(|(ek, _)| ek.as_str() != "cookie");
        merged.push((HeaderName::from_static("cookie"), val));
    }

    let mut map = HeaderMap::with_capacity(merged.len());
    if !ordered {
        for (k, v) in merged {
            map.append(k, v);
        }
        return map;
    }

    for slot in CHROME_FETCH_HEADER_ORDER {
        while let Some(pos) = merged.iter().position(|(k, _)| k.as_str() == *slot) {
            let (k, v) = merged.remove(pos);
            map.append(k, v);
        }
    }
    for (k, v) in merged {
        map.append(k, v);
    }
    map
}
