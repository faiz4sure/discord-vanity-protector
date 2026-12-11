# DVP architecture

DVP is a Rust daemon that watches a Discord server over the Gateway, reverts unauthorized vanity URL changes, and bans or kicks the account that made the change. At the network and protocol layer, it matches Discord Web running in Chrome 157 on Windows using BoringSSL TLS emulation (`wreq-util`), HTTP/2 REST requests, and `zlib-stream` Gateway compression.

## Runtime model

- **Async I/O**: built on `tokio` (`rt-multi-thread`) with `mimalloc` as the global allocator. Gateway ingestion, REST mutations, and webhook alerts run on separate tasks so alerts never block the socket loop.
- **Zero-DOM Gateway parsing**: incoming compressed frames are inflated through `flate2` (`zlib-rs`) into a reusable buffer and parsed into a borrowed `GatewayEnvelope` (`serde_json::value::RawValue`). DVP only deserializes the inner `d` payload for `OP 10`, `OP 9`, `READY`, `GUILD_UPDATE`, and `GUILD_AUDIT_LOG_ENTRY_CREATE`.
- **Single-owner session state**: gateway session state (`session_id`, `resume_gateway_url`, `derived_qos_token`, `last_sequence`, heartbeat ACK tracking) lives inside the connection loop without cross-task locks. Heartbeat timers and the 30-second `HELLO` deadline run in the same `tokio::select!` loop as the WebSocket reader.
- **Shared entrypoint**: both the standalone binary (`src/main.rs`) and the C FFI library (`src/ffi.rs`) call `dvp::run_engine` in `src/lib.rs`.

## Gateway and event lifecycle

```mermaid
sequenceDiagram
    autonumber
    participant D as Discord Gateway (WSS)
    participant GW as Gateway Engine (gateway.rs)
    participant EV as Event Handler (event.rs)
    participant REV as Revert (revert.rs)
    participant PUN as Punish (punish.rs)
    participant API as Discord REST API (v9)

    Note over GW,D: Chrome 157 TLS handshake (HTTP/1.1 ALPN, no ALPS)
    GW->>D: Connect wss://gateway.discord.gg/?encoding=json&v=9&compress=zlib-stream
    GW->>D: OP 2 IDENTIFY (capabilities 1767421, web properties, qos_token)
    D-->>GW: OP 10 HELLO (heartbeat_interval)
    D-->>GW: OP 0 READY (session_id, resume_gateway_url, qos_token)
    GW->>D: OP 41 UPDATE_TIME_SPENT_SESSION_ID
    GW->>D: OP 40 QOS_HEARTBEAT (ver 32, foregrounded)

    alt Vanity changed in audit mode
        D-->>GW: OP 0 GUILD_AUDIT_LOG_ENTRY_CREATE (action_type 1)
        GW->>EV: event::entry (mode check, executor check)
        par Parallel execution (tokio::join!)
            EV->>REV: revert_vanity(guild_id, code)
            REV->>API: PATCH /api/v9/guilds/{id}/vanity-url
            API-->>REV: 200 OK or 401 (code 60003)
        and
            EV->>PUN: punish_executor(guild_id, user_id, action)
            PUN->>API: PUT /bans or DELETE /members
            API-->>PUN: 200 / 204
        end
    end
```

## Protection mode routing

```mermaid
flowchart TD
    A[Gateway dispatch] --> B{Event type}

    B -->|GUILD_AUDIT_LOG_ENTRY_CREATE| C{mode == audit?}
    C -->|No| C0[Return before parsing]
    C -->|Yes| C1{action_type == 1 and vanity_url_code changed?}
    C1 -->|No| C2[Ignore]
    C1 -->|Yes| C3{Selfbot or manager?}
    C3 -->|Yes| C4[Skip]
    C3 -->|No| C5{Whitelisted?}
    C5 -->|Yes| C6[Revert only]
    C5 -->|No| C7[Revert and punish in parallel]

    B -->|GUILD_UPDATE| D{mode == fast or normal?}
    D -->|No| D0[Return before parsing]
    D -->|Yes| D1{vanity_url_code != target?}
    D1 -->|No| D2[Ignore]
    D1 -->|Yes| D3{Mode}
    D3 -->|fast| D4[Revert immediately, no audit lookup]
    D3 -->|normal| D5[GET /audit-logs?action_type=1&limit=5]
    D5 --> D6{Executor found?}
    D6 -->|Yes| C3
    D6 -->|No| D7[Revert without punishment]
```

## MFA elevation flow

Discord returns HTTP 401 with `code: 60003` and an `mfa.ticket` when a vanity change needs MFA. DVP checks its 270-second in-memory `MfaCache` first, falls back to an unauthenticated `PATCH`, and completes `/api/v9/mfa/finish` using `totp_secret` (preferred when Discord offers `totp`) or `password` before caching the returned token and retrying the `PATCH`.

```mermaid
stateDiagram-v2
    [*] --> CheckCache
    CheckCache --> CachedPatch: Token in MfaCache (< 270s)
    CheckCache --> DirectPatch: Cache miss

    CachedPatch --> Done: 200 OK
    CachedPatch --> DirectPatch: 401/403 (invalidate cache)

    DirectPatch --> Done: 200 OK
    DirectPatch --> FinishMfa: 401 with code 60003

    FinishMfa --> RetryPatch: POST /api/v9/mfa/finish -> cache token (270s)
    FinishMfa --> Failed: Error or missing credentials

    RetryPatch --> Done: 200 OK
    RetryPatch --> Failed: Non-200
```

## Module breakdown

### `src/build.rs`
Resolves the current Discord Web `client_build_number` using a shared Chrome 157 `wreq` client with a 3-second timeout:
1. Queries `https://cordapi.dolfi.es/api/v2/properties/web` and reads `client.build_number`.
2. Falls back to fetching `https://discord.com/app` and extracting `"BUILD_NUMBER"` from the page HTML.
3. Falls back to the compiled default (`692354`) with `CHROME_VERSION = "157.0.0.0"`.

### `src/identity.rs`
Builds `WebSuperProperties` (encoded as Base64 for `X-Super-Properties`) and `WebGatewayProperties` (adding `is_fast_connect: false` and `gateway_connect_reasons: "COLD_START"`).
- `generate_launch_signature` generates a UUIDv4 with the 12 client-mod detection bits cleared.
- `encode_qos_token` encodes the `discord_protos.qos_token.v1.QosToken` protobuf message to standard Base64, appending the derived `qos_token` bytes from `READY` when available.

### `src/client.rs`
Creates two separate `wreq` clients from `wreq_util::Profile::Chrome157` + `Platform::Windows` (with `emulation-chromium-pki` enabled for Trust Anchor IDs):
- **REST client (`create_http_client`)**: enables cookie storage and sends Chrome 157 fetch headers (`sec-ch-ua*`, `x-super-properties`, `x-discord-locale`, `x-discord-timezone`, `x-debug-options`, `sec-fetch-*`, `referer`, `priority`, and `authorization`) in Chrome's fetch header order. `Origin` and `Content-Type` are only added on mutating requests (`PATCH`, `POST`, `PUT`, `DELETE`).
- **WebSocket client (`create_ws_client`)**: disables HTTP/2, forces ALPN to `HTTP1`, clears `alps_protocols`, omits `Authorization`, and sets Chrome's WebSocket upgrade header order.

### `src/gateway.rs`
Maintains the Gateway WebSocket connection (`wss://gateway.discord.gg/?encoding=json&v=9&compress=zlib-stream`) with a 15 MB read buffer:
- **Streaming decompression (`ZlibStreamDecoder`)**: uses `flate2` (`zlib-rs`) with a single-frame zero-copy fast path, full-buffer suffix check (`00 00 ff ff`) for fragmented frames, and buffer shrinking after large `READY` payloads.
- **Handshake and opcodes**: sends `OP 2 IDENTIFY` (`capabilities: 1767421`, `compress: false`, `qos_token`) or `OP 6 RESUME` immediately on open. On `OP 10 HELLO`, starts jittered `OP 40 QOS_HEARTBEAT` (`ver: 32`, `reasons: ["foregrounded"]`) and tracks `OP 11` ACKs. Server `OP 1` triggers an immediate `OP 40` and resets the timer.
- **Post-ready and resume**: `READY` stores `session_id`, `resume_gateway_url`, and `qos_token`, then sends `OP 41 UPDATE_TIME_SPENT_SESSION_ID` followed by `OP 40`. `RESUMED` sends `OP 3 PRESENCE_UPDATE` (`online`) and `OP 4 VOICE_STATE_UPDATE` (idle).
- **Reconnect rules**: enforces a 30-second `HELLO` deadline, drops zombie sockets on missed heartbeat ACKs, reconnects immediately without backoff on `OP 7`, and falls back to fresh `IDENTIFY` after 3 failed resumes, non-resumable `OP 9`, close codes `4007`/`4009`, or if the last ACK is older than 180 seconds.

### `src/event.rs`
Routes `GUILD_UPDATE` (`update`) and `GUILD_AUDIT_LOG_ENTRY_CREATE` (`entry`). Both functions check `[vanity].mode` before parsing JSON, borrow strings with `Cow` so escaped guild names never fail deserialization, and keep audit log `new_value` as `RawValue` so non-string guild settings in the same audit entry never drop vanity events. Authorized managers are skipped, whitelisted users trigger revert-only, and attackers trigger `revert::revert_vanity` and `punish::punish_executor` in parallel via `tokio::join!`.

### `src/revert.rs` and `src/totp.rs`
`revert.rs` sends `PATCH /api/v9/guilds/{guild_id}/vanity-url` with a single `429` retry, manages the 270-second `MfaCache`, and completes `POST /api/v9/mfa/finish` when Discord returns `60003`. `totp.rs` computes 6-digit RFC 6238 (HMAC-SHA1) codes locally and zeroes key material on drop.

### `src/punish.rs` and `src/audit.rs`
`punish.rs` bans (`PUT /guilds/{id}/bans/{user}`) or kicks (`DELETE /guilds/{id}/members/{user}`) with `X-Audit-Log-Reason: unauthorized vanity url change`. `audit.rs` queries `GET /guilds/{id}/audit-logs?action_type=1&limit=5` in `normal` mode to find the executor.

### `src/notify.rs` and `src/validator.rs`
`notify.rs` sends attack embeds to the configured webhook on a detached `tokio::spawn` task with `engine_latency_us` and `total_elapsed_ms`. `validator.rs` checks `GET /api/v9/users/@me` on the configured interval (default 2 hours) and posts a webhook alert on `401`.

### `src/config.rs`, `src/lib.rs`, `src/main.rs`, and `src/ffi.rs`
`config.rs` loads and validates `config.toml` (enforcing at most 2 managers and validating `totp_secret` at startup). `lib.rs` hosts `run_engine`. `main.rs` runs `run_engine("config.toml")` alongside OS shutdown signals. `ffi.rs` exports `dvp_start(const char *config_path)` on a dedicated background Tokio thread guarded by an `AtomicBool`.
