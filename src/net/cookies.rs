// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 Faiz

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use time::OffsetDateTime;
use time::format_description::OwnedFormatItem;
use time::format_description::well_known::{Rfc2822, Rfc3339};
use tracing::warn;
use url::Url;

const MAX_COOKIES_TOTAL: usize = 256;
const MAX_COOKIES_PER_DOMAIN: usize = 64;

static TMP_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

static HTTP_DATE_FMT_2YR: LazyLock<Option<OwnedFormatItem>> = LazyLock::new(|| {
    time::format_description::parse_owned::<2>(
        "[weekday], [day padding:zero]-[month repr:short]-[year repr:last_two] [hour]:[minute]:[second] GMT",
    )
    .ok()
});

static HTTP_DATE_FMT_4YR_DASH: LazyLock<Option<OwnedFormatItem>> = LazyLock::new(|| {
    time::format_description::parse_owned::<2>(
        "[weekday repr:short], [day padding:zero]-[month repr:short]-[year] [hour]:[minute]:[second] GMT",
    )
    .ok()
});

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SavedCookie {
    uri: String,
    raw: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires_unix: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    secure: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    http_only: Option<bool>,
}

#[derive(Clone)]
struct CookieEntry {
    name: String,
    value: String,
    domain: String,
    host_only: bool,
    path: String,
    expires_unix: Option<i64>,
    secure: bool,
    http_only: bool,
    created_seq: u64,
    last_access_seq: u64,
}

impl fmt::Debug for CookieEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CookieEntry")
            .field("name", &self.name)
            .field("value_len", &self.value.len())
            .field("domain", &self.domain)
            .field("path", &self.path)
            .field("secure", &self.secure)
            .field("http_only", &self.http_only)
            .field("persistent", &self.expires_unix.is_some())
            .finish_non_exhaustive()
    }
}

impl CookieEntry {
    fn is_expired(&self, now_unix: i64) -> bool {
        self.expires_unix.is_some_and(|exp| exp <= now_unix)
    }

    fn matches_host(&self, host: &str) -> bool {
        let h = host.to_ascii_lowercase();
        let d = self.domain.to_ascii_lowercase();
        if self.host_only {
            h == d
        } else {
            let bare = d.strip_prefix('.').unwrap_or(&d);
            h == bare || h.ends_with(&format!(".{bare}"))
        }
    }

    fn matches_path(&self, req_path: &str) -> bool {
        let p = if req_path.is_empty() { "/" } else { req_path };
        if p == self.path {
            return true;
        }
        if let Some(rest) = p.strip_prefix(&self.path) {
            return self.path.ends_with('/') || rest.starts_with('/');
        }
        false
    }

    fn to_saved(&self) -> SavedCookie {
        let scheme = if self.secure { "https" } else { "http" };
        let host = self.domain.trim_start_matches('.');
        let mut attrs = vec![
            format!("{}={}", self.name, self.value),
            format!("Path={}", self.path),
        ];
        if !self.host_only {
            attrs.push(format!("Domain={}", self.domain));
        }
        if let Some(exp) = self.expires_unix
            && let Ok(dt) = OffsetDateTime::from_unix_timestamp(exp)
            && let Ok(formatted) = dt.format(&Rfc2822)
        {
            attrs.push(format!("Expires={formatted}"));
        }
        if self.secure {
            attrs.push("Secure".to_string());
        }
        if self.http_only {
            attrs.push("HttpOnly".to_string());
        }
        SavedCookie {
            uri: format!("{scheme}://{host}{}", self.path),
            raw: attrs.join("; "),
            name: Some(self.name.clone()),
            value: Some(self.value.clone()),
            domain: Some(self.domain.clone()),
            host_only: Some(self.host_only),
            path: Some(self.path.clone()),
            expires_unix: self.expires_unix,
            secure: Some(self.secure),
            http_only: Some(self.http_only),
        }
    }
}

#[derive(Default)]
struct JarState {
    entries: Vec<CookieEntry>,
    seq: u64,
}

pub struct CookieJar {
    path: PathBuf,
    state: Mutex<JarState>,
    last_saved: Mutex<Vec<SavedCookie>>,
}

impl fmt::Debug for CookieJar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.state.lock().map_or(0, |s| s.entries.len());
        f.debug_struct("CookieJar")
            .field("cookie_count", &count)
            .finish()
    }
}

impl CookieJar {
    pub fn load(path: PathBuf) -> Arc<Self> {
        let now = now_unix_secs();
        let mut saved: Vec<SavedCookie> = match fs::read_to_string(&path) {
            Ok(raw) => serde_json::from_str(&raw).unwrap_or_else(|e| {
                warn!(
                    "failed to parse {}: {e}; starting with empty cookie store",
                    path.display()
                );
                Vec::new()
            }),
            Err(_) => Vec::new(),
        };
        saved.retain(|c| c.expires_unix.is_none_or(|exp| exp > now));

        let mut jar_state = JarState::default();
        for cookie in &saved {
            apply_saved_cookie(&mut jar_state, cookie, now);
        }
        evict_and_cap(&mut jar_state, now);

        Arc::new(Self {
            path,
            state: Mutex::new(jar_state),
            last_saved: Mutex::new(saved),
        })
    }

    pub fn in_memory() -> Arc<Self> {
        Arc::new(Self {
            path: PathBuf::new(),
            state: Mutex::new(JarState::default()),
            last_saved: Mutex::new(Vec::new()),
        })
    }

    pub fn clear_and_delete(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.entries.clear();
        }
        if let Ok(mut saved) = self.last_saved.lock() {
            saved.clear();
        }
        if !self.path.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.path);
        }
    }

    fn persist_if_changed(&self, persistent: Vec<SavedCookie>) {
        if self.path.as_os_str().is_empty() {
            return;
        }
        let mut guard = self.last_saved.lock().unwrap_or_else(|e| e.into_inner());
        if *guard == persistent {
            return;
        }
        *guard = persistent;
        if guard.is_empty() {
            let _ = fs::remove_file(&self.path);
            return;
        }
        if let Err(e) = save_cookies(&self.path, &guard) {
            warn!("failed to save cookies to {}: {e}", self.path.display());
        }
    }

    pub fn apply_set_cookies(&self, url: &Url, raw_headers: &[String]) {
        if raw_headers.is_empty() {
            return;
        }
        let now = now_unix_secs();
        let persistent = {
            let Ok(mut state) = self.state.lock() else {
                return;
            };
            let mut changed = false;
            for raw in raw_headers {
                changed |= apply_single_cookie(&mut state, url, raw, now);
            }
            let evicted = evict_and_cap(&mut state, now);
            if !changed && !evicted {
                return;
            }
            // persist only non-session cookies (e.g. __dcfduid, __sdcfduid) like real chrome restarts
            state
                .entries
                .iter()
                .filter(|c| c.expires_unix.is_some() && !c.is_expired(now))
                .map(CookieEntry::to_saved)
                .collect::<Vec<_>>()
        };

        self.persist_if_changed(persistent);
    }

    pub fn cookie_header_for_url(&self, url: &Url) -> Option<String> {
        let host = url.host_str()?;
        let is_secure = matches!(url.scheme(), "https" | "wss");
        let path = url.path();
        let now = now_unix_secs();

        let mut guard = self.state.lock().ok()?;
        let mut matched_indices: Vec<usize> = guard
            .entries
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                c.matches_host(host)
                    && c.matches_path(path)
                    && (!c.secure || is_secure)
                    && !c.is_expired(now)
            })
            .map(|(i, _)| i)
            .collect();

        if matched_indices.is_empty() {
            return None;
        }

        // update access sequence on read so eviction is true lru
        guard.seq = guard.seq.wrapping_add(1);
        let access_seq = guard.seq;
        for &idx in &matched_indices {
            guard.entries[idx].last_access_seq = access_seq;
        }

        // rfc 6265 §5.4: longer path first, then earlier creation time
        matched_indices.sort_by(|&a, &b| {
            let ca = &guard.entries[a];
            let cb = &guard.entries[b];
            cb.path
                .len()
                .cmp(&ca.path.len())
                .then_with(|| ca.created_seq.cmp(&cb.created_seq))
        });

        Some(
            matched_indices
                .into_iter()
                .map(|i| {
                    let c = &guard.entries[i];
                    format!("{}={}", c.name, c.value)
                })
                .collect::<Vec<_>>()
                .join("; "),
        )
    }

    pub fn len(&self) -> usize {
        self.state.lock().map_or(0, |s| s.entries.len())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn apply_saved_cookie(state: &mut JarState, saved: &SavedCookie, now: i64) -> bool {
    if let (
        Some(name),
        Some(value),
        Some(domain),
        Some(host_only),
        Some(path),
        Some(expires_unix),
        Some(secure),
        Some(http_only),
    ) = (
        saved.name.as_ref(),
        saved.value.as_ref(),
        saved.domain.as_ref(),
        saved.host_only,
        saved.path.as_ref(),
        saved.expires_unix,
        saved.secure,
        saved.http_only,
    ) {
        if expires_unix <= now {
            return false;
        }
        state.seq = state.seq.wrapping_add(1);
        let seq = state.seq;
        let entry = CookieEntry {
            name: name.clone(),
            value: value.clone(),
            domain: domain.clone(),
            host_only,
            path: path.clone(),
            expires_unix: Some(expires_unix),
            secure,
            http_only,
            created_seq: seq,
            last_access_seq: seq,
        };
        if let Some(i) = state.entries.iter().position(|c| {
            c.name == entry.name
                && c.domain.eq_ignore_ascii_case(&entry.domain)
                && c.path == entry.path
        }) {
            let mut updated = entry;
            updated.created_seq = state.entries[i].created_seq;
            state.entries[i] = updated;
        } else {
            state.entries.push(entry);
        }
        return true;
    }

    // backward compatibility with legacy { uri, raw } entries
    if let Ok(url) = Url::parse(&saved.uri) {
        return apply_single_cookie(state, &url, &saved.raw, now);
    }
    false
}

fn apply_single_cookie(state: &mut JarState, url: &Url, raw: &str, now: i64) -> bool {
    let Some(req_host) = url.host_str() else {
        return false;
    };
    let is_secure_origin = matches!(url.scheme(), "https" | "wss");
    let default_path = default_cookie_path(url.path());

    let Some(parsed) = parse_set_cookie(raw, req_host, &default_path, is_secure_origin, now) else {
        return false;
    };

    let idx = state.entries.iter().position(|c| {
        c.name == parsed.name
            && c.domain.eq_ignore_ascii_case(&parsed.domain)
            && c.path == parsed.path
    });

    if parsed.is_expired(now) {
        if let Some(i) = idx {
            state.entries.remove(i);
            return true;
        }
        return false;
    }

    state.seq = state.seq.wrapping_add(1);
    let mut entry = parsed;
    entry.last_access_seq = state.seq;

    if let Some(i) = idx {
        let same = state.entries[i].value == entry.value
            && state.entries[i].expires_unix == entry.expires_unix
            && state.entries[i].secure == entry.secure
            && state.entries[i].http_only == entry.http_only;
        entry.created_seq = state.entries[i].created_seq;
        state.entries[i] = entry;
        !same
    } else {
        entry.created_seq = state.seq;
        state.entries.push(entry);
        true
    }
}

fn evict_and_cap(state: &mut JarState, now: i64) -> bool {
    let before = state.entries.len();
    state.entries.retain(|c| !c.is_expired(now));

    let mut per_domain: HashMap<String, usize> = HashMap::new();
    for c in &state.entries {
        *per_domain
            .entry(c.domain.trim_start_matches('.').to_ascii_lowercase())
            .or_insert(0) += 1;
    }

    for (dom, count) in per_domain {
        if count <= MAX_COOKIES_PER_DOMAIN {
            continue;
        }
        let to_drop = count - MAX_COOKIES_PER_DOMAIN;
        let mut indices: Vec<(usize, u64)> = state
            .entries
            .iter()
            .enumerate()
            .filter(|(_, c)| c.domain.trim_start_matches('.').eq_ignore_ascii_case(&dom))
            .map(|(i, c)| (i, c.last_access_seq))
            .collect();
        indices.sort_by_key(|&(_, seq)| seq);
        let drop_set: std::collections::HashSet<usize> =
            indices.into_iter().take(to_drop).map(|(i, _)| i).collect();
        let mut cur = 0usize;
        state.entries.retain(|_| {
            let keep = !drop_set.contains(&cur);
            cur += 1;
            keep
        });
    }

    if state.entries.len() > MAX_COOKIES_TOTAL {
        state.entries.sort_by_key(|c| c.last_access_seq);
        let overflow = state.entries.len() - MAX_COOKIES_TOTAL;
        state.entries.drain(0..overflow);
    }

    state.entries.len() != before
}

fn parse_set_cookie(
    raw: &str,
    req_host: &str,
    default_path: &str,
    is_secure_origin: bool,
    now: i64,
) -> Option<CookieEntry> {
    let mut parts = raw.split(';');
    let name_val = parts.next()?.trim();
    let (name, value) = name_val.split_once('=')?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let value = value.trim();

    let mut domain: Option<String> = None;
    let mut path: Option<String> = None;
    let mut max_age: Option<i64> = None;
    let mut expires: Option<i64> = None;
    let mut secure = false;
    let mut http_only = false;
    let mut same_site: Option<String> = None;

    for attr in parts {
        let attr = attr.trim();
        if attr.is_empty() {
            continue;
        }
        let (k, v) = match attr.split_once('=') {
            Some((k, v)) => (k.trim().to_ascii_lowercase(), Some(v.trim())),
            None => (attr.to_ascii_lowercase(), None),
        };
        match k.as_str() {
            "domain" => {
                if let Some(dv) = v.filter(|s| !s.is_empty()) {
                    let norm = dv.trim_start_matches('.').to_ascii_lowercase();
                    domain = Some(norm);
                }
            }
            "path" => {
                if let Some(pv) = v.filter(|s| s.starts_with('/')) {
                    path = Some(pv.to_string());
                }
            }
            "max-age" => {
                if let Some(mv) = v
                    && let Ok(secs) = mv.parse::<i64>()
                {
                    max_age = Some(secs);
                }
            }
            "expires" => {
                if let Some(ev) = v {
                    expires = parse_http_date(ev);
                }
            }
            "secure" => secure = true,
            "httponly" => http_only = true,
            "samesite" => {
                if let Some(sv) = v {
                    same_site = Some(sv.to_string());
                }
            }
            _ => {}
        }
    }

    if same_site
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("none"))
        && !secure
    {
        return None;
    }

    if secure && !is_secure_origin {
        return None;
    }

    let req_host_lc = req_host.to_ascii_lowercase();
    let (final_domain, host_only) = match domain {
        Some(d) => {
            // reject trailing dots and single-label public suffixes (e.g. Domain=com)
            if d.is_empty() || d.ends_with('.') || (!d.contains('.') && d != "localhost") {
                return None;
            }
            if !domain_matches_request(&req_host_lc, &d) {
                return None;
            }
            (format!(".{d}"), false)
        }
        None => (req_host_lc.clone(), true),
    };

    let final_path = path.unwrap_or_else(|| default_path.to_string());

    if name.starts_with("__Secure-") && (!secure || !is_secure_origin) {
        return None;
    }
    if name.starts_with("__Host-")
        && (!secure || !is_secure_origin || !host_only || final_path != "/")
    {
        return None;
    }

    // rfc 6265: max-age takes precedence over expires
    let expires_unix = if let Some(secs) = max_age {
        Some(if secs <= 0 {
            0
        } else {
            now.saturating_add(secs)
        })
    } else {
        expires
    };

    Some(CookieEntry {
        name: name.to_string(),
        value: value.to_string(),
        domain: final_domain,
        host_only,
        path: final_path,
        expires_unix,
        secure,
        http_only,
        created_seq: 0,
        last_access_seq: 0,
    })
}

fn domain_matches_request(req_host: &str, cookie_domain: &str) -> bool {
    if req_host == cookie_domain {
        return true;
    }
    let unbracketed = req_host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(req_host);
    // reject ip literals (including bracketed ipv6) for subdomain matching
    if unbracketed.parse::<std::net::IpAddr>().is_ok() {
        return false;
    }
    req_host.ends_with(&format!(".{cookie_domain}"))
}

fn default_cookie_path(uri_path: &str) -> String {
    if uri_path.is_empty() || !uri_path.starts_with('/') {
        return "/".to_string();
    }
    match uri_path.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(idx) => uri_path[..idx].to_string(),
    }
}

fn parse_http_date(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if let Ok(dt) = OffsetDateTime::parse(trimmed, &Rfc2822) {
        return Some(dt.unix_timestamp());
    }
    if let Ok(dt) = OffsetDateTime::parse(trimmed, &Rfc3339) {
        return Some(dt.unix_timestamp());
    }
    if let Some(fmt) = HTTP_DATE_FMT_2YR.as_ref()
        && let Ok(dt) = OffsetDateTime::parse(trimmed, fmt)
    {
        return Some(dt.unix_timestamp());
    }
    if let Some(fmt_dash) = HTTP_DATE_FMT_4YR_DASH.as_ref()
        && let Ok(dt) = OffsetDateTime::parse(trimmed, fmt_dash)
    {
        return Some(dt.unix_timestamp());
    }
    None
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn save_cookies(path: &PathBuf, cookies: &[SavedCookie]) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let seq = TMP_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(format!(".{}.{seq}.tmp", std::process::id()));
    let tmp_path = PathBuf::from(tmp_os);
    let serialized = serde_json::to_string_pretty(cookies)?;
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
