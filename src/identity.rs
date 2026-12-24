// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 Faiz

use crate::build::{WebBuild, chrome_profile_metadata};
use crate::config::ClientOs;
use base64::Engine;
use serde::Serialize;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize)]
pub struct WebSuperProperties {
    pub os: &'static str,
    pub browser: &'static str,
    pub device: &'static str,
    pub device_model_name: &'static str,
    pub system_locale: &'static str,
    pub has_client_mods: bool,
    pub browser_user_agent: String,
    pub browser_version: String,
    pub os_version: &'static str,
    pub referrer: &'static str,
    pub referring_domain: &'static str,
    pub referrer_current: &'static str,
    pub referring_domain_current: &'static str,
    pub release_channel: &'static str,
    pub client_build_number: u32,
    pub client_event_source: Option<&'static str>,
    pub client_launch_id: String,
    pub launch_signature: String,
    pub client_heartbeat_session_id: String,
    pub client_app_state: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct WebGatewayProperties {
    #[serde(flatten)]
    pub super_props: WebSuperProperties,
    pub is_fast_connect: bool,
    pub gateway_connect_reasons: &'static str,
}

#[derive(Debug, Clone)]
pub struct WebIdentity {
    pub os: ClientOs,
    pub user_agent: String,
    pub sec_ch_ua: String,
    pub sec_ch_ua_platform: &'static str,
    pub encoded_super_properties: String,
    pub gateway_properties: WebGatewayProperties,
    pub initialization_timestamp_ms: u64,
}

pub fn user_agent_for_os(os: ClientOs) -> String {
    chrome_profile_metadata(os).1
}

pub fn create_web_identity(build: &WebBuild, os: ClientOs) -> WebIdentity {
    let client_launch_id = Uuid::new_v4().to_string();
    let client_heartbeat_session_id = Uuid::new_v4().to_string();
    let launch_signature = generate_launch_signature();
    let initialization_timestamp_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;

    let (browser_version, user_agent, sec_ch_ua) = chrome_profile_metadata(os);
    let (os_name, os_version, sec_ch_ua_platform) = match os {
        ClientOs::Windows => ("Windows", "10", "\"Windows\""),
        ClientOs::Linux => ("Linux", "", "\"Linux\""),
    };

    let super_props = WebSuperProperties {
        os: os_name,
        browser: "Chrome",
        device: "",
        device_model_name: "",
        system_locale: "en-US",
        has_client_mods: false,
        browser_user_agent: user_agent.clone(),
        browser_version,
        os_version,
        referrer: "",
        referring_domain: "",
        referrer_current: "",
        referring_domain_current: "",
        release_channel: "stable",
        client_build_number: build.client_build_number,
        client_event_source: None,
        client_launch_id,
        launch_signature,
        client_heartbeat_session_id,
        client_app_state: "focused",
    };

    let super_json = serde_json::to_string(&super_props).unwrap_or_default();
    let encoded_super_properties =
        base64::engine::general_purpose::STANDARD.encode(super_json.as_bytes());

    let gateway_properties = WebGatewayProperties {
        super_props,
        is_fast_connect: false,
        gateway_connect_reasons: "COLD_START",
    };

    WebIdentity {
        os,
        user_agent,
        sec_ch_ua,
        sec_ch_ua_platform,
        encoded_super_properties,
        gateway_properties,
        initialization_timestamp_ms,
    }
}

pub fn encode_qos_token(is_active: bool, derived_b64: Option<&str>) -> String {
    let mut buf = Vec::with_capacity(64);
    // field 1: client_provided { is_active }
    if is_active {
        buf.extend_from_slice(&[0x0a, 0x02, 0x08, 0x01]);
    } else {
        buf.extend_from_slice(&[0x0a, 0x00]);
    }

    // field 2: derived bytes from ready.d.qos_token
    if let Some(b64) = derived_b64
        && let Ok(derived_bytes) = base64::engine::general_purpose::STANDARD.decode(b64)
        && !derived_bytes.is_empty()
    {
        buf.push(0x12);
        write_varint(&mut buf, derived_bytes.len() as u64);
        buf.extend_from_slice(&derived_bytes);
    }

    base64::engine::general_purpose::STANDARD.encode(&buf)
}

fn write_varint(buf: &mut Vec<u8>, mut val: u64) {
    while val >= 0x80 {
        buf.push(((val as u8) & 0x7f) | 0x80);
        val >>= 7;
    }
    buf.push(val as u8);
}

// clear 12 mod detection bit positions for clean client signature
fn generate_launch_signature() -> String {
    let mod_bits: u128 = (1 << 119)
        | (1 << 108)
        | (1 << 100)
        | (1 << 91)
        | (1 << 84)
        | (1 << 75)
        | (1 << 61)
        | (1 << 55)
        | (1 << 48)
        | (1 << 38)
        | (1 << 24)
        | (1 << 11);

    let random_val = Uuid::new_v4().as_u128();
    let clean_val = random_val & !mod_bits;
    Uuid::from_u128(clean_val).to_string()
}
