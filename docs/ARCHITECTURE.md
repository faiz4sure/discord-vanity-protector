# DVP Architecture

DVP is a Rust daemon that watches a Discord server over the Gateway, reverts unauthorized vanity URL changes as soon as they land, and bans or kicks the account responsible.

At the wire level, DVP impersonates Discord Web on Windows or Linux using `rama = "=0.5.0"` with embedded desktop Chrome profiles (Chrome 158 on Windows, Chrome 152 on Linux), BoringSSL TLS/HTTP/2/HTTP/3 emulation, browser-ordered headers, `zlib-stream` Gateway compression, and live web build numbers. macOS profiles are not supported.

## System Topology and Runtime Boundaries

![DVP System Topology and Runtime Boundaries](../assets/dvp-system-topology.svg)

Both the standalone executable (`src/main.rs`) and the C FFI shared library (`src/ffi.rs`, exporting `dvp_start(const char *config_path)`) enter through `dvp::run_engine_with_shutdown` in `src/lib.rs`. The binary installs `mimalloc` as the global allocator to keep allocator contention out of the JSON and WebSocket hot paths, runs on `tokio`'s multi-threaded runtime, and listens for `SIGINT`, `SIGTERM`, and `SIGHUP` on Unix (or `Ctrl+C` on Windows) with a 30-second graceful shutdown window. The FFI entry point guards against duplicate starts with a static `AtomicBool` and spawns its own multi-threaded Tokio runtime on a dedicated OS thread.

At startup, the `[selfbot]` account must reach Gateway `READY` within 45 seconds. If `handoff = true` and a cached token from `sessions.json` fails with `4003` or `4004`, DVP attempts one automatic re-handoff before failing. Otherwise, fatal close codes (`4003`, `4004`, or `4014`) abort startup and fire `notify::send_token_alert` for `4003`/`4004`.

## Browser Impersonation and Network Layer

Five modules under `src/net/` plus `src/build.rs`, `src/identity.rs`, and `src/client.rs` build the wire identity and transport stack.

`src/build.rs` resolves the current Discord Web `client_build_number` with a 3-second timeout on a `rama` Chrome client matched to the configured `ClientOs`. It tries `https://cordapi.dolfi.es/api/v2/properties/web` first, falls back to scraping `"BUILD_NUMBER"` out of `https://discord.com/app`, and finally falls back to the compiled default (`700817`). Windows targets `CHROME_VERSION = "158.0.0.0"` and Linux targets `CHROME_VERSION_LINUX = "152.0.0.0"`.

`src/identity.rs` constructs `WebSuperProperties` (Base64-encoded for `X-Super-Properties`) and `WebGatewayProperties` (adding `is_fast_connect: false` and `gateway_connect_reasons: "COLD_START"`) for `ClientOs::Windows` or `ClientOs::Linux`. `generate_launch_signature` generates a UUIDv4 with the 12 bit positions Discord uses for client-mod detection cleared. `encode_qos_token` hand-encodes the `QosToken` protobuf message to Base64, appending the server-derived `qos_token` bytes from `READY` on subsequent reconnects.

`src/net/profile.rs` loads `rama`'s embedded `UserAgentDatabase` (or a custom JSON path from `DVP_CHROME_PROFILE`), selects the latest desktop Chromium profile for Windows or Linux with a deterministic `ProfileSeed`, and builds dual-stack HTTP/3 (QUIC + BoringSSL) + HTTP/2 + TCP connectors using a shared Hickory Cloudflare DNS resolver (falling back to the system resolver). WebSocket stacks disable connection pooling so reconnects never reuse dead sockets.

`src/net/client.rs` wraps the emulated HTTP stack in `HttpClient`, enforcing exact Chrome fetch header order (`CHROME_FETCH_HEADER_ORDER`) and HTTP/2 pseudo-header order (`:method`, `:authority`, `:scheme`, `:path`). When `prefer_http3` is enabled, HTTPS requests attempt HTTP/3 with a 5-second cap (`H3_ATTEMPT_MAX_TIMEOUT`) and fall back to HTTP/2 on error or timeout. Failed origins enter a per-origin cooldown stepping `15s`, `60s`, and `300s` (capped at 32 tracked origins).

`src/net/cookies.rs` implements a REST-only RFC 6265 cookie jar (`CookieJar`) stored in `cookies.json` next to `config.toml` with Unix mode `0600`. Only persistent cookies are written to disk, LRU caps limit storage to 64 cookies per domain and 256 total, and `cookies.json` is deleted on fatal `4003`/`4004` auth disconnects. WebSocket handshakes send zero cookies.

`src/net/ws.rs` wraps `rama`'s WebSocket handshake in `WsClient`, pinning `TargetHttpVersion(Version::HTTP_11)`, title-case HTTP/1.1 upgrade headers (`Http1ClientContextParams`), Chrome's upgrade header order (`CHROME_WS_HEADER_ORDER`), per-message deflate, and a 15 MB read buffer.

`src/client.rs` exposes three constructors on top of `src/net/`:

| Builder | Transport | Header and cookie behavior |
| :--- | :--- | :--- |
| `create_http_client` | Dual-stack H3/H2 with `CookieJar` | Sends 16 default Chrome fetch headers plus optional `authorization` in exact Chrome fetch order. |
| `create_minimal_http_client` | Dual-stack H3/H2 with `CookieJar` | Minimal headers with no `X-Super-Properties`, used only for `POST /api/v9/auth/handoff` so source tokens skip browser-binding checks. |
| `create_ws_client` | HTTP/1.1 ALPN WebSocket, no pool | Omits `Authorization` and cookies; sends Chrome upgrade headers in wire order. |

## Auth Handoff and Session Caching

![DVP Auth Handoff and Session Cache Flow](../assets/dvp-handoff-flow.svg)

`src/session.rs` (`SessionStore`) resolves tokens for `[selfbot]` when `handoff = true`. It posts the source token to `/api/v9/auth/handoff` with minimal headers, exchanges the returned `handoff_token` at `/api/v9/auth/handoff/exchange` using the configured Chrome OS identity with no `Authorization` header, and caches the new Chrome-bound token in `sessions.json` next to `config.toml`.

`sessions.json` stores a single flat entry (`key`, `os`, `token`, `updated_at_unix`), where `key` is a domain-separated double FNV-1a 64-bit hash of `(os, config_token)`. Changing `config.toml` token or `os` misses the cache and overwrites the old entry on the next handoff. Writes use a unique temp file (`sessions.json.<pid>.<seq>.tmp`) with Unix mode `0600`, `sync_all()`, and atomic `rename`. If a cached token fails startup with close code `4003` or `4004`, `rehandoff_once` deletes `sessions.json` and retries once per run before firing `notify::send_token_alert`. If a `4003` or `4004` disconnect happens after `READY` with `handoff = true`, DVP immediately deletes `sessions.json` before firing the alert. See [docs/HANDOFF.md](HANDOFF.md) for setup and protocol details.

## Gateway and Reactive Defense Pipeline

![Reactive Vanity Detection, Revert, and Punishment](../assets/dvp-reactive-pipeline.svg)

`src/gateway.rs` owns the WebSocket connection to `wss://gateway.discord.gg/?encoding=json&v=9&compress=zlib-stream` with a 15 MB read buffer. Every piece of session state (`session_id`, `resume_gateway_url`, `derived_qos_token`, `last_sequence`, heartbeat ACK tracking, resume failure counter) stays inside the connection loop with no cross-task locks.

Incoming binary frames pass through `ZlibStreamDecoder` (`flate2` with `zlib-rs`). Single-frame messages ending in `00 00 ff ff` decompress directly without copying into the staging buffer, and both buffers shrink back down after multi-megabyte `READY` payloads so memory does not stay pinned at peak size. Inflated JSON is deserialized into a borrowed `GatewayEnvelope` whose `d` field stays a raw `&RawValue`. DVP skips DOM parsing entirely for every dispatch event except `READY`, `RESUMED`, `USER_SETTINGS_PROTO_UPDATE`, `GUILD_UPDATE`, and `GUILD_AUDIT_LOG_ENTRY_CREATE`.

On socket open, `GatewayRunner` dispatches `OP 2 IDENTIFY` (`capabilities: 1767421`, `compress: false`, `qos_token`) or `OP 6 RESUME` immediately, matching Discord Web. After `OP 10 HELLO`, it schedules jittered `OP 40 QOS_HEARTBEAT` frames (`ver: 32`, `reasons: ["foregrounded"]`) and enforces a 30-second `HELLO` deadline plus zombie-socket detection on missed `OP 11` ACKs. Server `OP 1` triggers an immediate `OP 40` and resets the timer. `READY` parses preloaded `user_settings_proto`, sends `OP 4` / `OP 3` only when non-default, emits `OP 41` (time-spent session ID) followed by `OP 40`, and clears `suppress_initial_auth_alert`. `RESUMED` re-applies cached presence and voice state. Reconnects skip backoff on `OP 7`, stop permanently on fatal close codes `4003`, `4004`, and `4014`, and send `notify::send_token_alert` on `4003`/`4004` unless `suppress_initial_auth_alert` is active during a stale-cache startup attempt.

`src/event.rs` handles reactive routing before spending CPU on JSON deserialization:

1. `event::entry` handles `GUILD_AUDIT_LOG_ENTRY_CREATE` only when `[vanity].mode = "audit"`. It filters for the target guild, `action_type == 1`, and a `vanity_url_code` change. Audit `new_value` stays a `&RawValue` because Discord packs unrelated guild settings (integers, booleans, arrays) into the same `changes` array, and strict string deserialization would drop valid vanity events.
2. `event::update` handles `GUILD_UPDATE` only when `[vanity].mode` is `"fast"` or `"normal"`, borrowing guild names and vanity strings via `Cow` so escaped characters never break parsing. In `fast` mode it calls `revert::revert_vanity` immediately with no audit lookup or punishment. In `normal` mode it queries `GET /api/v9/guilds/{id}/audit-logs?action_type=1&limit=5` (`src/audit.rs`) to identify the executor first.
3. Once an executor is known, `act` ignores the selfbot account and configured managers (capped at 2 in `src/config.rs`). Whitelisted users trigger a revert without punishment. Everyone else triggers `revert::revert_vanity` and `punish::punish_executor` concurrently via `tokio::join!`.
4. `src/punish.rs` bans (`PUT /api/v9/guilds/{id}/bans/{user}` with `{"delete_message_seconds":0}`) or kicks (`DELETE /api/v9/guilds/{id}/members/{user}`) with percent-encoded `X-Audit-Log-Reason`.

## MFA Elevation

![Per-Account MFA Elevation and Cache Lifecycle](../assets/dvp-mfa-elevation.svg)

`src/account.rs` wraps the account in an `AccountClient` with its own `HttpClient`, TOTP key, optional password, 300-second `RwLock` MFA cache, and `tokio::sync::Mutex` (`mfa_mutex`).

Discord gates vanity mutations behind HTTP `401` with `code: 60003` and an `mfa.ticket`. `AccountClient::send_with_mfa` attaches any non-expired cached token on the first attempt. On a `60003` challenge, `finish_mfa` acquires `mfa_mutex` so concurrent requests do not race on separate tickets. After acquiring the lock, it re-checks the cache in case a sibling task just refreshed it, then picks a method via `select_mfa_method` (preferring `totp` whenever Discord offers it and `totp_secret` is configured, falling back to `password`), posts to `/api/v9/mfa/finish`, caches the returned token for 300 seconds, and retries the original request. If `/mfa/finish` fails (missing credentials, HTTP error, password rejection with `60008`, or missing token), it logs the error and returns `None`.

`src/totp.rs` implements RFC 6238 (6-digit HMAC-SHA1, 30-second UTC window) with zero external crypto dependencies. `TotpKey` precomputes the 64-byte `ipad` and `opad` blocks, rejects secrets shorter than 16 Base32 characters (10 decoded bytes), and scrubs key material with `std::ptr::write_volatile` plus a `SeqCst` compiler fence on `Drop`.

`src/account.rs` also decodes user snowflake IDs from standard tokens (skipping `mfa.` tokens until `READY` returns the numeric ID), computes creation timestamps against the Discord epoch (`1_420_070_400_000`), and logs a warning once if an account is younger than 90 days.

## Token Auth Alerts and Webhooks

`src/gateway.rs` treats close codes `4003` and `4004` as fatal authentication errors, stops cleanly without looping, and calls `notify::send_token_alert` to `[logging].webhook_url` (unless `suppress_initial_auth_alert` is set on a cached handoff token while `rehandoff_once` tries once).

`src/notify.rs` sends all incident and token-failure embeds on detached `tokio::spawn` tasks using a shared 5-second plain `rama` `HttpClient` (`build_plain_http_stack`), keeping webhook latency off the Gateway and revert paths. Every embed uses `BLACK_EMBED_COLOR = 0x010101` because Discord treats `0x000000` as unset grey.

## Module Reference

| File | Responsibility |
| :--- | :--- |
| `src/main.rs` | Standalone binary entrypoint, `mimalloc` global allocator, OS shutdown signals. |
| `src/ffi.rs` | C ABI `dvp_start(const char *config_path)` wrapper for Python, Node.js, and Bun loaders. |
| `src/lib.rs` | Engine orchestration, `SessionStore` resolution, 45s `READY` gate with single re-handoff. |
| `src/config.rs` | TOML parsing and validation (`ClientOs`, `handoff`, manager cap of 2, TOTP parsing). |
| `src/build.rs` | Live Discord Web `client_build_number` resolution (`cordapi` -> `discord.com/app` scrape -> `700817` fallback) for Windows Chrome 158 and Linux Chrome 152. |
| `src/identity.rs` | Windows/Linux Chrome `WebSuperProperties`, `WebGatewayProperties`, mod-clean launch signature, protobuf `qos_token`. |
| `src/net/mod.rs` | Re-exports for the `rama` networking stack (`HttpClient`, `WsClient`, `CookieJar`, `TransportMode`). |
| `src/net/profile.rs` | Embedded Chrome UA database selection, deterministic seed, BoringSSL TLS + H3/H2/TCP and WS stack builders. |
| `src/net/client.rs` | `HttpClient` with Chrome fetch header ordering, H2 pseudo-header order, and H3-to-H2 fallback with per-origin cooldowns. |
| `src/net/cookies.rs` | REST-only RFC 6265 cookie vault (`cookies.json`, mode `0600`, LRU caps, zero cookies on WS). |
| `src/net/ws.rs` | `WsClient` HTTP/1.1 ALPN WebSocket upgrade with title-case Chrome headers and 15 MB read buffer. |
| `src/client.rs` | Chrome REST, minimal `/auth/handoff` REST, and Gateway WS client constructors over `src/net/`. |
| `src/session.rs` | Two-step `/auth/handoff` -> `/auth/handoff/exchange` flow, single-entry `0600` `sessions.json` cache with double FNV-1a key, single re-handoff, runtime `4003`/`4004` invalidation. |
| `src/gateway.rs` | `zlib-stream` Gateway loop, `OP 2`/`6`/`40`/`41` handling, `USER_SETTINGS_PROTO_UPDATE`, heartbeat watchdog, `4003`/`4004` session invalidation & webhook alerts. |
| `src/account.rs` | `AccountClient`, serialized 300s `MfaCache`, 90-day snowflake age check. |
| `src/totp.rs` | Zero-dependency RFC 6238 HMAC-SHA1 TOTP generator with volatile key scrubbing on `Drop`. |
| `src/event.rs` | `audit`/`normal`/`fast` event routing, selfbot/manager/whitelist filtering, parallel revert + punish. |
| `src/revert.rs` | Vanity `PATCH` helper (`revert_vanity` with 429 retry). |
| `src/punish.rs` | Attacker ban (`PUT /bans`) and kick (`DELETE /members`) calls with percent-encoded audit log reason. |
| `src/audit.rs` | REST audit-log executor lookup (`GET /audit-logs?action_type=1&limit=5`) for `normal` mode. |
| `src/notify.rs` | Detached `0x010101` black-accent webhook embeds for attacks and `4003`/`4004` token failures. |
