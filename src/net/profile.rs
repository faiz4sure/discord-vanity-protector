// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 Faiz

use crate::config::ClientOs;
use crate::net::client::HttpClient;
use anyhow::{Context, Result};
use rama::dns::client::{DnsConnectorLayer, HickoryDnsResolver};
use rama::error::BoxError;
use rama::graceful::WeakScope;
use rama::http::client::{EasyHttpWebClient, Http3Connector, HttpConnectorLayer};
use rama::http::layer::decompression::{DecompressionBody, DecompressionLayer};
use rama::http::{Body, Request, Response};
use rama::quic::profile::replay::ConnectionProfileCompiler as QuicConnectionProfileCompiler;
use rama::quic::tls::{BoringTlsProvider, QuicClientConfigProvider};
use rama::service::BoxService;
use rama::tls::boring::client::profile::compiler::ConnectionProfileCompiler as TlsConnectionProfileCompiler;
use rama::tls::client::TlsClientConfig;
use rama::ua::layer::emulate::{
    ProfileEmulateHttpConnectModifier, ProfileEmulateLayer, ProfileSelectFallback,
};
use rama::ua::profile::selection::ProfileSeed;
use rama::ua::profile::selection::database::{ProfileCandidateFilter, UserAgentDatabase};
use rama::ua::profile::selection::variants::ProfileSelector;
use rama::ua::{DeviceKind, PlatformKind, UserAgentKind};
use rama::{Layer, Service};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tracing::{debug, info, warn};

pub const CHROME_VERSION_ENV: &str = "DVP_CHROME_PROFILE";
const REMOTE_PROFILE_BASE_URL: &str =
    "https://github.com/faiz4sure/discord-vanity-protector/releases/download/chrome-profiles";
const PROFILE_REFRESH_INTERVAL: Duration = Duration::from_secs(24 * 3600);
const PROFILE_FETCH_TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportMode {
    LiveDualStack,
    LocalLoopback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileSource {
    Embedded,
    RemoteCache,
    CustomJson,
}

pub type EmulatedHttpStack = BoxService<Request<Body>, Response<DecompressionBody<Body>>, BoxError>;

type WsBoxFuture = Pin<Box<dyn Future<Output = Result<Response<Body>, BoxError>> + Send + 'static>>;

// hides BoxService lifetime from rustc hrtb send solver in rama-ws handshakes
#[derive(Clone)]
pub struct EmulatedWsStack(BoxService<Request<Body>, Response<Body>, BoxError>);

impl Service<Request<Body>> for EmulatedWsStack {
    type Output = Response<Body>;
    type Error = BoxError;

    fn serve(
        &self,
        input: Request<Body>,
    ) -> impl Future<Output = Result<Self::Output, Self::Error>> + Send + '_ {
        let inner = self.0.clone();
        let fut: WsBoxFuture = Box::pin(async move { inner.serve(input).await });
        fut
    }
}

static UA_DB: OnceLock<(Arc<UserAgentDatabase>, ProfileSource)> = OnceLock::new();
static UA_DB_INIT: Mutex<()> = Mutex::new(());
static SHARED_DNS: OnceLock<HickoryDnsResolver> = OnceLock::new();

pub fn load_ua_db() -> Result<(Arc<UserAgentDatabase>, ProfileSource)> {
    if let Some(cached) = UA_DB.get() {
        return Ok((Arc::clone(&cached.0), cached.1));
    }

    let _guard = UA_DB_INIT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(cached) = UA_DB.get() {
        return Ok((Arc::clone(&cached.0), cached.1));
    }

    let loaded = load_ua_db_uncached()?;
    let _ = UA_DB.set((Arc::clone(&loaded.0), loaded.1));
    Ok(loaded)
}

fn load_ua_db_uncached() -> Result<(Arc<UserAgentDatabase>, ProfileSource)> {
    if let Ok(path) = std::env::var(CHROME_VERSION_ENV) {
        let trimmed = path.trim();
        if !trimmed.is_empty() {
            match std::fs::read(trimmed) {
                Ok(bytes) => match UserAgentDatabase::try_from_json_slice(&bytes) {
                    Ok(db) => {
                        info!("loaded custom chrome profile db from {trimmed}");
                        return Ok((Arc::new(db), ProfileSource::CustomJson));
                    }
                    Err(e) => {
                        warn!(
                            "failed to parse custom profile db at {trimmed}: {e}; falling back to embedded profiles"
                        );
                    }
                },
                Err(e) => {
                    warn!(
                        "failed to read custom profile db at {trimmed}: {e}; falling back to embedded profiles"
                    );
                }
            }
        }
    }

    let db = UserAgentDatabase::try_embedded()
        .map_err(|e| anyhow::anyhow!("embedded ua db init failed: {e}"))?;
    Ok((Arc::new(db), ProfileSource::Embedded))
}

fn platform_for_os(os: ClientOs) -> PlatformKind {
    match os {
        ClientOs::Windows => PlatformKind::Windows,
        ClientOs::Linux => PlatformKind::Linux,
    }
}

fn cache_path_for_os(config_path: &str, os: ClientOs) -> PathBuf {
    Path::new(config_path)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join(format!("chrome_profile_{}.json", os.as_str()))
}

fn parse_valid_profile_db(bytes: &[u8], os: ClientOs) -> Result<UserAgentDatabase> {
    let db = UserAgentDatabase::try_from_json_slice(bytes)
        .map_err(|e| anyhow::anyhow!("invalid profile json: {e}"))?;
    let filter = ProfileCandidateFilter {
        client: Some(UserAgentKind::Chromium.as_str()),
        platform: Some(platform_for_os(os)),
        device: Some(DeviceKind::Desktop),
        latest_versions: Some(1),
        ..Default::default()
    };
    let candidates = db
        .candidates(filter)
        .map_err(|e| anyhow::anyhow!("profile candidate query failed: {e}"))?;
    if candidates.is_empty() {
        anyhow::bail!(
            "profile json has no desktop chrome entry for {}",
            os.as_str()
        );
    }
    Ok(db)
}

async fn fetch_remote_profile_bytes(os: ClientOs) -> Result<Vec<u8>> {
    let stack = build_plain_http_stack()?;
    let client = HttpClient::plain(stack, PROFILE_FETCH_TIMEOUT);
    let mut url = format!("{REMOTE_PROFILE_BASE_URL}/chrome-{}.json", os.as_str());

    // github release downloads redirect to release-assets.githubusercontent.com
    for _ in 0..4 {
        let resp = client.get(&url).send().await?;
        let status = resp.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let next = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .filter(|loc| loc.starts_with("https://"))
                .ok_or_else(|| anyhow::anyhow!("redirect missing https location header"))?;
            url = next.to_string();
            continue;
        }
        if status != 200 {
            anyhow::bail!("remote profile returned http {status}");
        }
        return Ok(resp.text().await?.into_bytes());
    }
    anyhow::bail!("too many redirects fetching remote chrome profile")
}

// best-effort sync of latest windows/linux chrome profile from github releases; falls back cleanly to embedded
pub async fn init_chrome_profile(config_path: &str, os: ClientOs) {
    if UA_DB.get().is_some() {
        return;
    }
    if std::env::var(CHROME_VERSION_ENV)
        .ok()
        .is_some_and(|v| !v.trim().is_empty())
    {
        let _ = load_ua_db();
        return;
    }

    let cache_path = cache_path_for_os(config_path, os);
    let cache_is_fresh = std::fs::metadata(&cache_path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < PROFILE_REFRESH_INTERVAL);

    if !cache_is_fresh {
        match fetch_remote_profile_bytes(os).await {
            Ok(bytes) => match parse_valid_profile_db(&bytes, os) {
                Ok(db) => {
                    let tmp = cache_path.with_extension("json.tmp");
                    if std::fs::write(&tmp, &bytes).is_ok() {
                        let _ = std::fs::rename(&tmp, &cache_path);
                    }
                    let _ = UA_DB.set((Arc::new(db), ProfileSource::RemoteCache));
                    info!(
                        "loaded latest chrome profile for {} from github releases",
                        os.as_str()
                    );
                    return;
                }
                Err(e) => debug!("ignoring unusable remote chrome profile: {e}"),
            },
            Err(e) => debug!("remote chrome profile unavailable ({e}); checking local cache"),
        }
    }

    if let Ok(bytes) = std::fs::read(&cache_path) {
        match parse_valid_profile_db(&bytes, os) {
            Ok(db) => {
                let _ = UA_DB.set((Arc::new(db), ProfileSource::RemoteCache));
                info!(
                    "loaded cached chrome profile for {} from {}",
                    os.as_str(),
                    cache_path.display()
                );
                return;
            }
            Err(e) => warn!(
                "cached chrome profile at {} is invalid ({e}); falling back to embedded",
                cache_path.display()
            ),
        }
    }

    let _ = load_ua_db();
}

pub fn active_chrome_info(os: ClientOs) -> Option<(u32, String)> {
    let (db, _) = load_ua_db().ok()?;
    let filter = ProfileCandidateFilter {
        client: Some(UserAgentKind::Chromium.as_str()),
        platform: Some(platform_for_os(os)),
        device: Some(DeviceKind::Desktop),
        latest_versions: Some(1),
        ..Default::default()
    };
    let candidates = db.candidates(filter).ok()?;
    let best = candidates.iter().max_by_key(|c| c.profile.ua_version)?;
    let major = best.profile.ua_version? as u32;
    let ua = best.profile.ua_str()?.to_string();
    Some((major, ua))
}

pub fn desktop_chrome_selector_for_os(os: ClientOs) -> ProfileSelector {
    ProfileSelector {
        client: Some(UserAgentKind::Chromium.as_str().into()),
        platform: Some(platform_for_os(os)),
        device: Some(DeviceKind::Desktop),
        latest_versions: Some(1),
        ..Default::default()
    }
}

pub fn desktop_chrome_selector() -> ProfileSelector {
    desktop_chrome_selector_for_os(ClientOs::Windows)
}

fn shared_dns_resolver() -> Result<HickoryDnsResolver> {
    if let Some(cached) = SHARED_DNS.get() {
        return Ok(cached.clone());
    }
    let resolved = match HickoryDnsResolver::try_new_cloudflare() {
        Ok(r) => r,
        Err(e) => {
            warn!("cloudflare dns resolver init failed ({e}); falling back to system resolver");
            HickoryDnsResolver::try_new_system()
                .map_err(|err| anyhow::anyhow!("system dns resolver init failed: {err}"))?
        }
    };
    let _ = SHARED_DNS.set(resolved.clone());
    Ok(SHARED_DNS.get().cloned().unwrap_or(resolved))
}

// deterministic seed so tls/h2/h3 profile selection stays consistent across reconnects
pub fn deterministic_profile_seed(os: ClientOs) -> ProfileSeed {
    let mut out = [0u8; 32];
    let os_tag = os.as_str().as_bytes();
    for (i, slot) in out.iter_mut().enumerate() {
        let mut h = 0xcbf2_9ce4_8422_2325u64 ^ (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        for &b in b"dvp-rama-chrome-seed-v1:".iter().chain(os_tag.iter()) {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        *slot = (h >> ((i % 8) * 8)) as u8;
    }
    ProfileSeed(out)
}

pub fn build_http_stack(mode: TransportMode, os: ClientOs) -> Result<EmulatedHttpStack> {
    let tls_cfg = TlsClientConfig::default_http();

    match mode {
        TransportMode::LiveDualStack => {
            let (db, _) = load_ua_db()?;
            let selector = desktop_chrome_selector_for_os(os);
            let seed = deterministic_profile_seed(os);
            let scope = WeakScope::detached();
            let dns = shared_dns_resolver()?;

            // wrap quic leg so clienthello, transport params, and h3 settings match selected profile
            let quic_provider: Arc<dyn QuicClientConfigProvider> =
                Arc::new(BoringTlsProvider::new());
            let h3_connector = Http3Connector::builder(scope.clone())
                .with_tls_config(tls_cfg.clone())
                .with_tls_provider(Arc::clone(&quic_provider))
                .build_lazy()
                .map_err(|e| anyhow::anyhow!("http3 connector init failed: {e}"))?;
            let h3_emulated =
                ProfileEmulateHttpConnectModifier::new(h3_connector).with_connection_compiler(
                    QuicConnectionProfileCompiler::new(tls_cfg.clone(), quic_provider),
                );
            let h3_with_dns = DnsConnectorLayer::with_resolver(dns.clone()).into_layer(h3_emulated);

            // omit request-modifier layer so client.rs owns exact wire header order
            let inner_client = EasyHttpWebClient::connector_builder(scope.clone())
                .with_default_tcp_connector()
                .with_dns_resolver(dns)
                .without_proxy_support()
                .with_tls_support_using_boringssl(tls_cfg.clone())
                .map_connector(|connector| {
                    ProfileEmulateHttpConnectModifier::new(connector)
                        .with_connection_compiler(TlsConnectionProfileCompiler::new(tls_cfg))
                })
                .with_custom_http_connector(
                    HttpConnectorLayer::<Body>::new(scope).with_http3_connector(h3_with_dns),
                )
                .map_connector(Service::boxed)
                .with_default_connection_pool()
                .build_client()
                .boxed();

            Ok((
                DecompressionLayer::new().with_insert_accept_encoding_header(false),
                ProfileEmulateLayer::new(db)
                    .with_selector(selector)
                    .with_seed(seed)
                    .with_select_fallback(ProfileSelectFallback::SameClient)
                    .with_try_auto_detect_user_agent(false),
            )
                .into_layer(inner_client)
                .boxed())
        }
        TransportMode::LocalLoopback => {
            let inner_client = EasyHttpWebClient::connector_builder(WeakScope::detached())
                .with_default_tcp_connector()
                .with_default_dns_connector()
                .without_proxy_support()
                .with_tls_support_using_boringssl(tls_cfg)
                .with_default_http_connector::<Body>()
                .map_connector(Service::boxed)
                .with_default_connection_pool()
                .build_client()
                .boxed();

            Ok(DecompressionLayer::new()
                .with_insert_accept_encoding_header(false)
                .into_layer(inner_client)
                .boxed())
        }
    }
}

pub fn build_plain_http_stack() -> Result<EmulatedHttpStack> {
    let tls_cfg = TlsClientConfig::default_http();
    let dns = shared_dns_resolver()?;
    let inner_client = EasyHttpWebClient::connector_builder(WeakScope::detached())
        .with_default_tcp_connector()
        .with_dns_resolver(dns)
        .without_proxy_support()
        .with_tls_support_using_boringssl(tls_cfg)
        .with_default_http_connector::<Body>()
        .map_connector(Service::boxed)
        .with_default_connection_pool()
        .build_client()
        .boxed();

    Ok(DecompressionLayer::new()
        .with_insert_accept_encoding_header(false)
        .into_layer(inner_client)
        .boxed())
}

pub fn build_ws_stack(mode: TransportMode, os: ClientOs) -> Result<EmulatedWsStack> {
    let tls_cfg = TlsClientConfig::default_http();

    match mode {
        TransportMode::LiveDualStack => {
            let (db, _) = load_ua_db()?;
            let selector = desktop_chrome_selector_for_os(os);
            let seed = deterministic_profile_seed(os);
            let dns = shared_dns_resolver().context("ws dns resolver init")?;
            let inner = EasyHttpWebClient::connector_builder(WeakScope::detached())
                .with_default_tcp_connector()
                .with_dns_resolver(dns)
                .without_proxy_support()
                .with_tls_support_using_boringssl(tls_cfg.clone())
                .map_connector(|connector| {
                    ProfileEmulateHttpConnectModifier::new(connector)
                        .with_connection_compiler(TlsConnectionProfileCompiler::new(tls_cfg))
                })
                .with_default_http_connector::<Body>()
                .map_connector(Service::boxed)
                // never reuse dead sockets across gateway reconnects
                .without_connection_pool()
                .build_client()
                .boxed();

            Ok(EmulatedWsStack(
                ProfileEmulateLayer::new(db)
                    .with_selector(selector)
                    .with_seed(seed)
                    .with_select_fallback(ProfileSelectFallback::SameClient)
                    .with_try_auto_detect_user_agent(false)
                    .into_layer(inner)
                    .boxed(),
            ))
        }
        TransportMode::LocalLoopback => {
            let inner = EasyHttpWebClient::connector_builder(WeakScope::detached())
                .with_default_tcp_connector()
                .with_default_dns_connector()
                .without_proxy_support()
                .with_tls_support_using_boringssl(tls_cfg)
                .with_default_http_connector::<Body>()
                .map_connector(Service::boxed)
                .without_connection_pool()
                .build_client();
            Ok(EmulatedWsStack(
                rama::layer::MapErrLayer::new(BoxError::from)
                    .into_layer(inner)
                    .boxed(),
            ))
        }
    }
}
