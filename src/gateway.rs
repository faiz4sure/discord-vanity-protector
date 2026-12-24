// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 Faiz

use crate::{
    account::{self, AccountClient},
    config::Config,
    event,
    identity::{WebIdentity, encode_qos_token},
    net::{WsClient, ws::Message},
    session::SessionStore,
};
use anyhow::{Context, Result, bail};
use base64::Engine;
use flate2::{Decompress, FlushDecompress, Status};
use futures_util::{SinkExt, StreamExt};
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue};
use std::borrow::Cow;
use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tokio::time::Sleep;
use tracing::{debug, error, info, warn};

const GATEWAY_QUERY: &str = "encoding=json&v=9&compress=zlib-stream";
const DEFAULT_GATEWAY_HOST: &str = "wss://gateway.discord.gg";
const WEB_CAPABILITIES: u32 = 1767421;
const QOS_VERSION: u8 = 32;
const VOICE_FLAG_ALLOW_VOICE_RECORDING: u32 = 1 << 1;
const USER_SETTINGS_PROTO_PRELOADED: u8 = 1;
const PRESENCE_RATE_LIMIT_COUNT: usize = 5;
const PRESENCE_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(20);
const ZLIB_SUFFIX: [u8; 4] = [0x00, 0x00, 0xff, 0xff];
const HELLO_TIMEOUT: Duration = Duration::from_secs(30);
const RESUME_MAX_AGE: Duration = Duration::from_secs(180);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatewayStatus {
    Connecting,
    Ready { user_id: String, username: String },
    Reconnecting,
    Fatal(String),
    Stopped,
}

pub struct GatewayRunner {
    pub token: String,
    pub ws_client: WsClient,
    pub identity: WebIdentity,
    pub config: Arc<Config>,
    pub account: Arc<AccountClient>,
    pub cookies: Arc<crate::net::cookies::CookieJar>,
    pub session_store: Arc<SessionStore>,
    pub shutdown_rx: watch::Receiver<bool>,
    pub status_tx: watch::Sender<GatewayStatus>,
    pub age_checked: bool,
    pub suppress_initial_auth_alert: bool,
}

#[derive(Deserialize)]
struct GatewayEnvelope<'a> {
    op: u8,
    s: Option<i64>,
    t: Option<&'a str>,
    #[serde(borrow)]
    d: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct HelloData {
    heartbeat_interval: u64,
}

#[derive(Deserialize)]
struct ReadyData<'a> {
    user: Option<ReadyUser<'a>>,
    session_id: Option<&'a str>,
    #[serde(borrow)]
    resume_gateway_url: Option<Cow<'a, str>>,
    qos_token: Option<&'a str>,
    #[serde(borrow)]
    user_settings_proto: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct ReadyUser<'a> {
    id: &'a str,
    #[serde(borrow)]
    username: Cow<'a, str>,
}

#[derive(Deserialize)]
struct UserSettingsProtoUpdateData<'a> {
    #[serde(borrow)]
    settings: UserSettingsProtoRef<'a>,
    #[serde(default)]
    partial: Option<bool>,
}

#[derive(Deserialize)]
struct UserSettingsProtoRef<'a> {
    #[serde(rename = "type")]
    kind: u8,
    #[serde(borrow)]
    proto: Cow<'a, str>,
}

#[derive(Serialize)]
struct GatewayCommand<T: Serialize> {
    op: u8,
    d: T,
}

#[derive(Serialize)]
struct PresenceUpdateData<'a> {
    status: &'a str,
    since: u64,
    activities: [(); 0],
    afk: bool,
}

#[derive(Serialize)]
struct VoiceStateUpdateData {
    guild_id: Option<&'static str>,
    channel_id: Option<&'static str>,
    self_mute: bool,
    self_deaf: bool,
    self_video: bool,
    flags: u32,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ParsedUserSettings {
    // discord web replaces whole top-level messages on partial updates (f.RK)
    has_status: bool,
    status: Option<String>,
    has_clips: bool,
    allow_voice_recording: Option<bool>,
}

fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut val = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = *buf.get(*pos)?;
        *pos += 1;
        if shift == 63 && byte > 1 {
            return None;
        }
        val |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(val);
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
}

fn read_len_delimited<'a>(buf: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    let len = usize::try_from(read_varint(buf, pos)?).ok()?;
    let end = pos.checked_add(len)?;
    let slice = buf.get(*pos..end)?;
    *pos = end;
    Some(slice)
}

fn skip_field(buf: &[u8], pos: &mut usize, wire_type: u64) -> Option<()> {
    match wire_type {
        0 => {
            read_varint(buf, pos)?;
        }
        1 => {
            *pos = pos.checked_add(8)?;
            if *pos > buf.len() {
                return None;
            }
        }
        2 => {
            read_len_delimited(buf, pos)?;
        }
        5 => {
            *pos = pos.checked_add(4)?;
            if *pos > buf.len() {
                return None;
            }
        }
        _ => return None,
    }
    Some(())
}

fn normalize_presence_status(raw: &str) -> &'static str {
    match raw {
        "online" => "online",
        "offline" => "offline",
        "idle" => "idle",
        "dnd" => "dnd",
        "invisible" => "invisible",
        "streaming" => "streaming",
        // discord web maps "unknown" (and unrecognized values) to "online" after connection_open
        _ => "online",
    }
}

fn merge_string_wrapper(buf: &[u8], out: &mut Option<String>) -> Option<()> {
    let mut pos = 0;
    let mut saw_field = false;
    while pos < buf.len() {
        let tag = read_varint(buf, &mut pos)?;
        let field = tag >> 3;
        let wire = tag & 0x07;
        if field == 0 {
            return None;
        }
        if field == 1 && wire == 2 {
            let bytes = read_len_delimited(buf, &mut pos)?;
            let raw = std::str::from_utf8(bytes).ok()?;
            *out = Some(normalize_presence_status(raw).to_string());
            saw_field = true;
        } else {
            skip_field(buf, &mut pos, wire)?;
        }
    }
    // preserve prior value on repeated empty wrappers (matches protobuf-ts)
    if !saw_field && out.is_none() {
        *out = Some("online".to_string());
    }
    Some(())
}

fn merge_bool_wrapper(buf: &[u8], out: &mut Option<bool>) -> Option<()> {
    let mut pos = 0;
    let mut saw_field = false;
    while pos < buf.len() {
        let tag = read_varint(buf, &mut pos)?;
        let field = tag >> 3;
        let wire = tag & 0x07;
        if field == 0 {
            return None;
        }
        if field == 1 && wire == 0 {
            *out = Some(read_varint(buf, &mut pos)? != 0);
            saw_field = true;
        } else {
            skip_field(buf, &mut pos, wire)?;
        }
    }
    // proto3 omits false scalar fields, so a first empty BoolValue means false
    if !saw_field && out.is_none() {
        *out = Some(false);
    }
    Some(())
}

fn parse_preloaded_user_settings(b64: &str) -> Option<ParsedUserSettings> {
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    let mut parsed = ParsedUserSettings::default();
    let mut pos = 0;
    while pos < bytes.len() {
        let tag = read_varint(&bytes, &mut pos)?;
        let field = tag >> 3;
        let wire = tag & 0x07;
        if field == 0 {
            return None;
        }
        match (field, wire) {
            // field 11: StatusSettings { 1: StringValue status }
            (11, 2) => {
                parsed.has_status = true;
                let msg = read_len_delimited(&bytes, &mut pos)?;
                let mut sub = 0;
                while sub < msg.len() {
                    let s_tag = read_varint(msg, &mut sub)?;
                    let s_field = s_tag >> 3;
                    let s_wire = s_tag & 0x07;
                    if s_field == 0 {
                        return None;
                    }
                    if s_field == 1 && s_wire == 2 {
                        let wrap = read_len_delimited(msg, &mut sub)?;
                        merge_string_wrapper(wrap, &mut parsed.status)?;
                    } else {
                        skip_field(msg, &mut sub, s_wire)?;
                    }
                }
            }
            // field 19: ClipsSettings { 1: BoolValue allow_voice_recording }
            (19, 2) => {
                parsed.has_clips = true;
                let msg = read_len_delimited(&bytes, &mut pos)?;
                let mut sub = 0;
                while sub < msg.len() {
                    let s_tag = read_varint(msg, &mut sub)?;
                    let s_field = s_tag >> 3;
                    let s_wire = s_tag & 0x07;
                    if s_field == 0 {
                        return None;
                    }
                    if s_field == 1 && s_wire == 2 {
                        let wrap = read_len_delimited(msg, &mut sub)?;
                        merge_bool_wrapper(wrap, &mut parsed.allow_voice_recording)?;
                    } else {
                        skip_field(msg, &mut sub, s_wire)?;
                    }
                }
            }
            _ => skip_field(&bytes, &mut pos, wire)?,
        }
    }
    Some(parsed)
}

struct ZlibStreamDecoder {
    decompressor: Decompress,
    compressed: Vec<u8>,
    out: Vec<u8>,
}

impl ZlibStreamDecoder {
    fn new() -> Self {
        Self {
            decompressor: Decompress::new(true),
            compressed: Vec::with_capacity(16 * 1024),
            out: Vec::with_capacity(64 * 1024),
        }
    }

    fn feed(&mut self, chunk: &[u8]) -> Result<Option<&[u8]>> {
        // fast-path single-frame messages without copying into compressed buffer
        let input: &[u8] = if self.compressed.is_empty() && chunk.ends_with(&ZLIB_SUFFIX) {
            chunk
        } else {
            self.compressed.extend_from_slice(chunk);
            if !self.compressed.ends_with(&ZLIB_SUFFIX) {
                return Ok(None);
            }
            &self.compressed
        };

        self.out.clear();
        // release peak capacity after multi-mb ready payloads
        if self.out.capacity() > 256 * 1024 {
            self.out.shrink_to(64 * 1024);
        }

        let mut consumed = 0usize;
        while consumed < input.len() {
            if self.out.len() == self.out.capacity() {
                let extra = self.out.capacity().max(64 * 1024);
                self.out.reserve(extra);
            }

            let before_in = self.decompressor.total_in();
            let before_out = self.out.len();
            let status = self.decompressor.decompress_vec(
                &input[consumed..],
                &mut self.out,
                FlushDecompress::Sync,
            )?;
            let read_in = (self.decompressor.total_in() - before_in) as usize;
            consumed += read_in;

            match status {
                Status::Ok => {
                    if read_in == 0 && self.out.len() == before_out {
                        if self.out.len() == self.out.capacity() {
                            self.out.reserve(64 * 1024);
                        } else {
                            break;
                        }
                    }
                }
                Status::BufError => {
                    if self.out.len() == self.out.capacity() {
                        self.out.reserve(self.out.capacity().max(64 * 1024));
                    } else if consumed >= input.len() {
                        break;
                    } else {
                        bail!("zlib-stream decompression stalled with BufError");
                    }
                }
                Status::StreamEnd => break,
            }
        }

        if !self.compressed.is_empty() {
            self.compressed.clear();
            if self.compressed.capacity() > 64 * 1024 {
                self.compressed.shrink_to(16 * 1024);
            }
        }
        Ok(Some(&self.out))
    }
}

struct SessionState {
    session_id: Option<String>,
    resume_gateway_url: Option<String>,
    derived_qos_token: Option<String>,
    presence_status: String,
    allow_voice_recording: bool,
    presence_expires_at: VecDeque<Instant>,
    last_sequence: i64,
    bot_user_id: String,
    bot_username: String,
    last_heartbeat_ack: Option<Instant>,
    resume_fail_count: u64,
    is_connected: bool,
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            session_id: None,
            resume_gateway_url: None,
            derived_qos_token: None,
            presence_status: "online".to_string(),
            allow_voice_recording: true,
            presence_expires_at: VecDeque::new(),
            last_sequence: 0,
            bot_user_id: String::new(),
            bot_username: String::new(),
            last_heartbeat_ack: None,
            resume_fail_count: 0,
            is_connected: false,
        }
    }
}

impl SessionState {
    fn voice_flags(&self) -> u32 {
        if self.allow_voice_recording {
            VOICE_FLAG_ALLOW_VOICE_RECORDING
        } else {
            0
        }
    }

    fn apply_user_settings(&mut self, parsed: ParsedUserSettings, partial: bool) {
        if !partial || parsed.has_status {
            self.presence_status = parsed.status.unwrap_or_else(|| "online".to_string());
        }
        if !partial || parsed.has_clips {
            self.allow_voice_recording = parsed.allow_voice_recording.unwrap_or(true);
        }
    }

    // matches discord web's 5-per-20s sliding window limiter on K.didCommit
    fn take_presence_slot(&mut self, now: Instant) -> Result<(), Duration> {
        while self.presence_expires_at.front().is_some_and(|&t| t <= now) {
            self.presence_expires_at.pop_front();
        }
        if self.presence_expires_at.len() < PRESENCE_RATE_LIMIT_COUNT {
            self.presence_expires_at
                .push_back(now + PRESENCE_RATE_LIMIT_WINDOW);
            Ok(())
        } else {
            let earliest = self.presence_expires_at[0];
            Err(earliest.saturating_duration_since(now))
        }
    }

    fn invalidate(&mut self) {
        self.session_id = None;
        self.resume_gateway_url = None;
        self.last_sequence = 0;
        self.resume_fail_count = 0;
        self.is_connected = false;
    }

    fn can_resume(&self) -> bool {
        self.session_id.is_some()
            && self.last_sequence > 0
            && self.resume_fail_count < 3
            && self
                .last_heartbeat_ack
                .is_none_or(|t| t.elapsed() < RESUME_MAX_AGE)
    }
}

enum ConnectionResult {
    Reconnected { resumable: bool, immediate: bool },
    Fatal(String),
    Stopped,
}

fn next_backoff(exp: &mut u32) -> Duration {
    *exp = (*exp + 1).min(5);
    let max_secs = (1u32 << *exp) as f64;
    Duration::from_secs_f64(rand::thread_rng().gen_range(0.5..max_secs))
}

async fn sleep_or_shutdown(dur: Duration, shutdown_rx: &mut watch::Receiver<bool>) -> bool {
    if *shutdown_rx.borrow() {
        return true;
    }
    tokio::select! {
        _ = tokio::time::sleep(dur) => false,
        res = shutdown_rx.changed() => res.is_err() || *shutdown_rx.borrow(),
    }
}

pub async fn run_gateway(mut runner: GatewayRunner) {
    let mut backoff_exp = 0u32;
    let mut session = SessionState::default();

    loop {
        if *runner.shutdown_rx.borrow() {
            let _ = runner.status_tx.send(GatewayStatus::Stopped);
            break;
        }

        let target_url = session
            .resume_gateway_url
            .clone()
            .unwrap_or_else(|| format!("{DEFAULT_GATEWAY_HOST}/?{GATEWAY_QUERY}"));

        info!("connecting to discord gateway: {target_url}");

        let res = run_single_connection(&mut runner, &mut session, &target_url).await;

        if std::mem::take(&mut session.is_connected) {
            backoff_exp = 0;
        }

        match res {
            Ok(ConnectionResult::Stopped) => {
                debug!("gateway stopped cleanly");
                let _ = runner.status_tx.send(GatewayStatus::Stopped);
                break;
            }
            Ok(ConnectionResult::Reconnected {
                resumable,
                immediate,
            }) => {
                let _ = runner.status_tx.send(GatewayStatus::Reconnecting);
                if !resumable {
                    session.invalidate();
                } else if !immediate {
                    session.resume_fail_count += 1;
                    if session.resume_fail_count >= 3 {
                        warn!(
                            "consecutive resume attempts failed ({}/3). falling back to fresh identify.",
                            session.resume_fail_count
                        );
                        session.invalidate();
                    }
                }

                if !immediate {
                    let delay = next_backoff(&mut backoff_exp);
                    debug!("reconnecting gateway in {:.2?}...", delay);
                    if sleep_or_shutdown(delay, &mut runner.shutdown_rx).await {
                        let _ = runner.status_tx.send(GatewayStatus::Stopped);
                        break;
                    }
                }
            }
            Ok(ConnectionResult::Fatal(err)) => {
                error!("fatal gateway connection error: {err}. stopping gateway.");
                if err.contains("4003") || err.contains("4004") {
                    runner.cookies.clear_and_delete();
                    if !runner.suppress_initial_auth_alert {
                        if runner.config.selfbot.handoff {
                            runner.session_store.invalidate();
                        }
                        crate::notify::send_token_alert(&runner.config, &err).await;
                    }
                }
                let _ = runner.status_tx.send(GatewayStatus::Fatal(err));
                break;
            }
            Err(e) => {
                let _ = runner.status_tx.send(GatewayStatus::Reconnecting);
                session.resume_fail_count += 1;
                if session.resume_fail_count >= 3 {
                    warn!(
                        "consecutive connection failures ({}/3). resetting session.",
                        session.resume_fail_count
                    );
                    session.invalidate();
                }
                let delay = next_backoff(&mut backoff_exp);
                warn!(
                    "gateway connection error: {e:#}. retrying in {:.2?}...",
                    delay
                );
                if sleep_or_shutdown(delay, &mut runner.shutdown_rx).await {
                    let _ = runner.status_tx.send(GatewayStatus::Stopped);
                    break;
                }
            }
        }
    }
}

fn presence_update_msg(status: &str) -> Message {
    let payload = GatewayCommand {
        op: 3,
        d: PresenceUpdateData {
            status,
            since: 0,
            activities: [],
            afk: false,
        },
    };
    Message::text(serde_json::to_string(&payload).expect("presence payload serialization"))
}

fn voice_state_update_msg(flags: u32) -> Message {
    let payload = GatewayCommand {
        op: 4,
        d: VoiceStateUpdateData {
            guild_id: None,
            channel_id: None,
            self_mute: false,
            self_deaf: false,
            self_video: false,
            flags,
        },
    };
    Message::text(serde_json::to_string(&payload).expect("voice state payload serialization"))
}

fn send_or_defer_presence(
    session: &mut SessionState,
    out_tx: &mpsc::UnboundedSender<Message>,
    pending: &mut Option<(String, Pin<Box<Sleep>>)>,
    status: &str,
) {
    match session.take_presence_slot(Instant::now()) {
        Ok(()) => {
            *pending = None;
            let _ = out_tx.send(presence_update_msg(status));
        }
        Err(wait) => {
            *pending = Some((status.to_string(), Box::pin(tokio::time::sleep(wait))));
        }
    }
}

fn qos_heartbeat_msg(seq: i64) -> Message {
    Message::text(
        json!({
            "op": 40,
            "d": {
                "seq": seq.max(0),
                "qos": {
                    "active": true,
                    "ver": QOS_VERSION,
                    "reasons": ["foregrounded"]
                }
            }
        })
        .to_string(),
    )
}

fn send_identify_or_resume(
    out_tx: &mpsc::UnboundedSender<Message>,
    token: &str,
    identity: &WebIdentity,
    session: &mut SessionState,
) -> Result<()> {
    if session.can_resume()
        && let Some(s_id) = session.session_id.as_deref()
    {
        let seq = session.last_sequence;
        let resume_payload = json!({
            "op": 6,
            "d": {
                "token": token,
                "session_id": s_id,
                "seq": seq
            }
        });
        out_tx.send(Message::text(resume_payload.to_string()))?;
        info!("opcode 6 resume dispatched (session_id={s_id}, seq={seq})");
        return Ok(());
    }

    session.last_sequence = 0;
    let qos_token = encode_qos_token(true, session.derived_qos_token.as_deref());

    let identify_payload = json!({
        "op": 2,
        "d": {
            "token": token,
            "capabilities": WEB_CAPABILITIES,
            "properties": identity.gateway_properties,
            "presence": {
                "status": "unknown",
                "since": 0,
                "activities": [],
                "afk": false
            },
            "compress": false,
            "client_state": {
                "guild_versions": {}
            },
            "qos_token": qos_token
        }
    });

    out_tx.send(Message::text(identify_payload.to_string()))?;
    info!("opcode 2 identify dispatched");
    Ok(())
}

async fn run_single_connection(
    runner: &mut GatewayRunner,
    session: &mut SessionState,
    gateway_url: &str,
) -> Result<ConnectionResult> {
    let websocket = tokio::select! {
        r = runner.ws_client.connect(gateway_url) => r.context("failed to establish websocket handshake")?,
        res = runner.shutdown_rx.changed() => {
            if res.is_err() || *runner.shutdown_rx.borrow() {
                return Ok(ConnectionResult::Stopped);
            }
            bail!("shutdown channel updated unexpectedly");
        }
    };

    let (mut ws_tx, mut ws_rx) = websocket.split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Message>();

    let writer_task = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if let Err(e) = ws_tx.send(msg).await {
                error!("failed to send websocket message: {e}");
                break;
            }
        }
    });

    // discord web dispatches identify/resume immediately on socket open
    send_identify_or_resume(&out_tx, &runner.token, &runner.identity, session)?;

    let mut decoder = ZlibStreamDecoder::new();
    let mut hello_deadline: Option<Pin<Box<Sleep>>> =
        Some(Box::pin(tokio::time::sleep(HELLO_TIMEOUT)));
    let mut hb_sleep: Option<Pin<Box<Sleep>>> = None;
    let mut hb_interval: Option<Duration> = None;
    let mut pending_presence: Option<(String, Pin<Box<Sleep>>)> = None;
    let mut heartbeat_ack = true;
    let mut outcome = ConnectionResult::Reconnected {
        resumable: true,
        immediate: false,
    };

    loop {
        let msg_result = tokio::select! {
            res = runner.shutdown_rx.changed() => {
                if res.is_err() || *runner.shutdown_rx.borrow() {
                    let _ = out_tx.send(Message::Close(None));
                    outcome = ConnectionResult::Stopped;
                    break;
                }
                continue;
            }
            next = ws_rx.next() => match next {
                Some(r) => r,
                None => break,
            },
            _ = async { hello_deadline.as_mut().unwrap().await }, if hello_deadline.is_some() => {
                warn!("hello timeout (30s) exceeded, closing connection");
                session.resume_gateway_url = None;
                break;
            }
            _ = async { hb_sleep.as_mut().unwrap().await }, if hb_sleep.is_some() => {
                if !heartbeat_ack {
                    error!("zombie gateway socket detected (missed heartbeat ack), closing connection");
                    break;
                }
                heartbeat_ack = false;
                if out_tx.send(qos_heartbeat_msg(session.last_sequence)).is_err() {
                    break;
                }
                debug!("heartbeat ping sent (op=40, seq={})", session.last_sequence);
                if let Some(interval) = hb_interval {
                    hb_sleep = Some(Box::pin(tokio::time::sleep(interval)));
                }
                continue;
            }
            _ = async { (&mut pending_presence.as_mut().unwrap().1).await }, if pending_presence.is_some() => {
                if let Some((status, _)) = pending_presence.take() {
                    send_or_defer_presence(session, &out_tx, &mut pending_presence, &status);
                }
                continue;
            }
        };

        let msg = match msg_result {
            Ok(m) => m,
            Err(e) => {
                warn!("websocket read error: {e}");
                break;
            }
        };

        let raw_bytes: &[u8] = match &msg {
            Message::Binary(b) => match decoder.feed(b) {
                Ok(Some(inflated)) => inflated,
                Ok(None) => continue,
                Err(e) => {
                    warn!("zlib-stream decompression error: {e}");
                    break;
                }
            },
            Message::Text(t) => t.as_bytes(),
            Message::Close(frame) => {
                let code: Option<u16> = frame.as_ref().map(|f| u16::from(f.code));
                let reason = frame.as_ref().map(|f| f.reason.as_ref()).unwrap_or("");
                warn!("gateway connection closed by server (code={code:?}, reason='{reason}')");

                if let Some(c) = code {
                    if c == 4004 {
                        outcome = ConnectionResult::Fatal(format!(
                            "authentication failed (close code 4004: {reason}) — token is invalid or revoked"
                        ));
                    } else if c == 4003 {
                        outcome = ConnectionResult::Fatal(format!(
                            "not authenticated / connection dismissed (close code 4003: {reason}) — token may be revoked, invalidated, or mismatched with client"
                        ));
                    } else if c == 4014 {
                        outcome = ConnectionResult::Fatal(format!(
                            "fatal close code {c} received: {reason}"
                        ));
                    } else if c == 4007 || c == 4009 {
                        outcome = ConnectionResult::Reconnected {
                            resumable: false,
                            immediate: false,
                        };
                    }
                }
                break;
            }
            _ => continue,
        };

        let env: GatewayEnvelope<'_> = match serde_json::from_slice(raw_bytes) {
            Ok(v) => v,
            Err(e) => {
                debug!("skipping malformed gateway payload: {e}");
                continue;
            }
        };

        if let Some(s) = env.s {
            session.last_sequence = s;
        }

        match env.op {
            10 => {
                hello_deadline = None;
                let interval_ms = env
                    .d
                    .and_then(|d| serde_json::from_str::<HelloData>(d.get()).ok())
                    .map(|h| h.heartbeat_interval)
                    .unwrap_or(41250);

                info!("opcode 10 hello received (heartbeat_interval: {interval_ms}ms)");
                let jitter_ms = rand::thread_rng().gen_range(0.0..interval_ms as f64) as u64;
                hb_interval = Some(Duration::from_millis(interval_ms));
                heartbeat_ack = true;
                hb_sleep = Some(Box::pin(tokio::time::sleep(Duration::from_millis(
                    jitter_ms,
                ))));
            }
            11 => {
                heartbeat_ack = true;
                session.last_heartbeat_ack = Some(Instant::now());
                debug!("heartbeat ack received");
            }
            1 => {
                // discord web replies to op 1 with op 40 and resets the timer
                heartbeat_ack = false;
                let _ = out_tx.send(qos_heartbeat_msg(session.last_sequence));
                if let Some(interval) = hb_interval {
                    hb_sleep = Some(Box::pin(tokio::time::sleep(interval)));
                }
                debug!("immediate qos heartbeat sent per gateway request");
            }
            0 => match env.t.unwrap_or("") {
                "READY" => {
                    runner.suppress_initial_auth_alert = false;
                    let ready = match env.d {
                        Some(d) => match serde_json::from_str::<ReadyData<'_>>(d.get()) {
                            Ok(r) => Some(r),
                            Err(e) => {
                                warn!("failed to deserialize READY payload: {e}");
                                None
                            }
                        },
                        None => None,
                    };

                    let (username, user_id) = ready
                        .as_ref()
                        .and_then(|r| r.user.as_ref())
                        .map(|u| (u.username.as_ref(), u.id))
                        .unwrap_or(("unknown", "0"));

                    session.bot_user_id = user_id.to_string();
                    session.bot_username = username.to_string();

                    if let Some(s_id) = ready.as_ref().and_then(|r| r.session_id) {
                        session.session_id = Some(s_id.to_string());
                    }

                    if let Some(resume_url) =
                        ready.as_ref().and_then(|r| r.resume_gateway_url.as_deref())
                    {
                        let base = resume_url.trim_end_matches('/');
                        session.resume_gateway_url = Some(format!("{base}/?{GATEWAY_QUERY}"));
                    }

                    if let Some(qt) = ready.as_ref().and_then(|r| r.qos_token) {
                        session.derived_qos_token = Some(qt.to_string());
                    }

                    let parsed_settings = match ready
                        .as_ref()
                        .and_then(|r| r.user_settings_proto.as_deref())
                    {
                        Some(proto) => match parse_preloaded_user_settings(proto) {
                            Some(p) => p,
                            None => {
                                warn!(
                                    "failed to decode READY user_settings_proto; falling back to defaults"
                                );
                                ParsedUserSettings::default()
                            }
                        },
                        None => ParsedUserSettings::default(),
                    };
                    session.apply_user_settings(parsed_settings, false);

                    session.resume_fail_count = 0;
                    session.is_connected = true;
                    session.last_heartbeat_ack = Some(Instant::now());
                    info!("ready: logged in as {username} ({user_id})");

                    if !runner.age_checked
                        && let Ok(uid) = user_id.parse::<u64>()
                    {
                        runner.age_checked = true;
                        account::warn_if_young_account(uid);
                    }

                    info!(
                        "if you encounter any issues or unexpected errors, please report them to our support server: https://discord.gg/nreK8UQwHW (actively maintained)"
                    );

                    let _ = runner.status_tx.send(GatewayStatus::Ready {
                        user_id: user_id.to_string(),
                        username: username.to_string(),
                    });

                    // discord web sends op 4 (when flags != 0), op 3 (when status != online), then op 41 + op 40
                    let voice_flags = session.voice_flags();
                    if voice_flags != 0 {
                        let _ = out_tx.send(voice_state_update_msg(voice_flags));
                    }
                    if session.presence_status != "online" {
                        let status = session.presence_status.clone();
                        send_or_defer_presence(session, &out_tx, &mut pending_presence, &status);
                    }

                    let super_props = &runner.identity.gateway_properties.super_props;
                    let ts_payload = json!({
                        "op": 41,
                        "d": {
                            "initialization_timestamp": runner.identity.initialization_timestamp_ms,
                            "session_id": super_props.client_heartbeat_session_id,
                            "client_launch_id": super_props.client_launch_id
                        }
                    });
                    let _ = out_tx.send(Message::text(ts_payload.to_string()));
                    let _ = out_tx.send(qos_heartbeat_msg(session.last_sequence));
                }
                "RESUMED" => {
                    session.resume_fail_count = 0;
                    session.is_connected = true;
                    session.last_heartbeat_ack = Some(Instant::now());
                    info!("gateway session resumed successfully (opcode 6)");
                    let _ = runner.status_tx.send(GatewayStatus::Ready {
                        user_id: session.bot_user_id.clone(),
                        username: session.bot_username.clone(),
                    });

                    // discord web calls K.forceUpdate() then $.forceUpdate() on resume with cached state
                    let status = session.presence_status.clone();
                    send_or_defer_presence(session, &out_tx, &mut pending_presence, &status);
                    let _ = out_tx.send(voice_state_update_msg(session.voice_flags()));
                }
                "USER_SETTINGS_PROTO_UPDATE" => {
                    let update = match env.d {
                        Some(d) => {
                            match serde_json::from_str::<UserSettingsProtoUpdateData<'_>>(d.get()) {
                                Ok(u) => Some(u),
                                Err(e) => {
                                    warn!("failed to deserialize USER_SETTINGS_PROTO_UPDATE: {e}");
                                    None
                                }
                            }
                        }
                        None => None,
                    };
                    if let Some(update) = update
                        && update.settings.kind == USER_SETTINGS_PROTO_PRELOADED
                    {
                        match parse_preloaded_user_settings(&update.settings.proto) {
                            Some(parsed) => {
                                let allow_voice_present = parsed.allow_voice_recording.is_some();
                                let prev_status = session.presence_status.clone();
                                let prev_flags = session.voice_flags();
                                session
                                    .apply_user_settings(parsed, update.partial.unwrap_or(false));
                                if session.is_connected {
                                    if session.presence_status != prev_status {
                                        let status = session.presence_status.clone();
                                        send_or_defer_presence(
                                            session,
                                            &out_tx,
                                            &mut pending_presence,
                                            &status,
                                        );
                                    }
                                    // matches web: clips?.allowVoiceRecording != null && update()
                                    let new_flags = session.voice_flags();
                                    if allow_voice_present && new_flags != prev_flags {
                                        let _ = out_tx.send(voice_state_update_msg(new_flags));
                                    }
                                }
                            }
                            None => warn!("failed to decode USER_SETTINGS_PROTO_UPDATE proto"),
                        }
                    }
                }
                "GUILD_UPDATE" => {
                    if let Some(raw_d) = env.d {
                        event::update(raw_d, &session.bot_user_id, &runner.account, &runner.config);
                    }
                }
                "GUILD_AUDIT_LOG_ENTRY_CREATE" => {
                    if let Some(raw_d) = env.d {
                        event::entry(raw_d, &session.bot_user_id, &runner.account, &runner.config);
                    }
                }
                _ => {}
            },
            7 => {
                warn!("gateway requested reconnect (opcode 7)");
                outcome = ConnectionResult::Reconnected {
                    resumable: true,
                    immediate: true,
                };
                break;
            }
            9 => {
                let resumable = env
                    .d
                    .and_then(|d| serde_json::from_str::<bool>(d.get()).ok())
                    .unwrap_or(false);
                if resumable {
                    warn!("invalid gateway session, but resumable (opcode 9)");
                } else {
                    warn!("invalid gateway session, non-resumable (opcode 9). clearing session.");
                }
                outcome = ConnectionResult::Reconnected {
                    resumable,
                    immediate: false,
                };
                break;
            }
            _ => {}
        }
    }

    drop(out_tx);
    // give writer a brief moment to flush close frame on clean stop
    if matches!(outcome, ConnectionResult::Stopped) {
        let _ = tokio::time::timeout(Duration::from_millis(250), writer_task).await;
    } else {
        writer_task.abort();
    }
    Ok(outcome)
}
