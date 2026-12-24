# OS Profile and Auth Handoff

## Quick setup

Two config keys under `[selfbot]` decide how DVP presents your Discord account on the wire: `os` and `handoff`.

```toml
[selfbot]
token = "YOUR_DISCORD_TOKEN"
os = "windows"
handoff = false
server_id = "123456789012345678"
```

Pick `os` based on the profile you want DVP to impersonate:

- `"windows"` (default): impersonates desktop Chrome 158 on Windows 10.
- `"linux"`: impersonates desktop Chrome 152 on Linux.

DVP parses `os` case-insensitively and exits with a configuration error on any other value. macOS is not supported.

Pick `handoff` based on where the token came from:

| Token source | `os` setting | `handoff` setting |
| :--- | :--- | :--- |
| Chrome or Brave on Windows | `"windows"` | `false` |
| Chrome or Brave on Linux | `"linux"` | `false` |
| Firefox, Edge, Opera, Safari | `"windows"` or `"linux"` | `true` |
| Discord Desktop, PTB, Canary | `"windows"` or `"linux"` | `true` |
| Android or iOS app | `"windows"` or `"linux"` | `true` |

With `handoff = false`, match `os` to the exact machine where you pulled the Chrome or Brave token. With `handoff = true`, DVP exchanges your source token for a fresh Chrome session on whatever `os` you selected (`"windows"` or `"linux"`).

If you do not want to deal with `handoff`, grab the token from Google Chrome or Brave on Windows or Linux and leave `handoff = false`.

---

## How it works

### Why Discord rejects mismatched tokens

Discord links session tokens to the client and browser fingerprint that created them. DVP connects as desktop Chrome (via `rama = "=0.5.0"` with embedded Chrome 158 on Windows and Chrome 152 on Linux).

If you feed a Firefox, Discord Desktop, or mobile token directly into DVP with `handoff = false`, the WebSocket often reaches `READY` and then gets booted a moment later with close code `4003` followed by `4004`.

### The two-step handoff flow

![DVP Auth Handoff and Session Cache Flow](../assets/dvp-handoff-flow.svg)

When `handoff = true`, `src/session.rs` (`SessionStore`) resolves a Chrome-bound token before opening the Gateway WebSocket or hitting account endpoints:

1. DVP checks `sessions.json` (in the same directory as `config.toml`) for an existing cached token keyed by `(os, config_token)`. On a cache hit, it skips the network exchange and connects with the cached Chrome token.
2. On a cache miss, DVP generates a fresh UUIDv4 `key` and posts `{"key": "<uuid>"}` to `POST https://discord.com/api/v9/auth/handoff`. This call uses `create_minimal_http_client` with your source token and minimal headers (no `X-Super-Properties` header), so Discord never compares the source token against a Chrome browser fingerprint.
3. Discord returns a short-lived `handoff_token`. DVP immediately posts `{"key": "<uuid>", "handoff_token": "<handoff_token>"}` to `POST https://discord.com/api/v9/auth/handoff/exchange` using the full Chrome REST client for your configured `os` and no `Authorization` header.
4. Discord responds with a new Chrome-bound session `token`. DVP stores that token in `sessions.json` and uses it for REST and Gateway traffic.

### How `sessions.json` caches sessions

`SessionStore` keeps a single cached session safe across restarts:

- `sessions.json` stores a single flat JSON object (`{ "key": "...", "os": "...", "token": "...", "updated_at_unix": ... }`).
- `key` is a domain-separated double FNV-1a 64-bit hash of `os + "\0" + config_token` (32 lowercase hex characters). Raw config tokens are never written to disk, and changing `config.toml` token or `os` misses the cache and overwrites the old entry on the next handoff instead of accumulating stale keys.
- File writes go to a unique temporary file (`sessions.json.<pid>.<seq>.tmp`) created with Unix mode `0600`, call `sync_all()`, and atomically `rename` over `sessions.json`.
- If the Gateway closes with `4003` or `4004` after reaching `READY` (runtime revocation) and `handoff = true`, DVP immediately deletes `sessions.json` before firing the webhook alert so a revoked token is never left stale on disk.

### Automatic single re-handoff on stale cache

A cached token in `sessions.json` can expire or get revoked outside DVP. When DVP starts with `handoff = true` and uses a cached token, it sets `suppress_initial_auth_alert = true` on `GatewayRunner` so a stale cache hit does not trigger a false webhook alarm right away.

If the Gateway closes with `4003` or `4004` before reaching `READY`:

1. DVP calls `SessionStore::rehandoff_once`. It checks an in-memory `rehandoff_used` flag.
2. On the first failure in that process run, it deletes `sessions.json`, performs one re-handoff, and retries the Gateway handshake with the new Chrome token.
3. If `rehandoff_once` has already run in the current process, it refuses to loop, stops cleanly, and calls `notify::send_token_alert` to `[logging].webhook_url`.

Once the Gateway reaches `READY`, `suppress_initial_auth_alert` flips back to `false` so any later `4003` or `4004` disconnect invalidates `sessions.json` and fires a webhook alert immediately.

### Practical limits

- Handoff tokens are single-use, short-lived, and tied to the IP address that created them. Run DVP on the same network interface during startup.
- Discord rate-limits `/auth/handoff` as a shared endpoint (`429` error code `40062`), and cooldowns can last up to an hour.
- Each handoff exchange creates a new Chrome session visible under User Settings, Devices in Discord.
- If a source token itself is revoked, `/auth/handoff` fails before step 2 and logs the HTTP status and a truncated response body (up to 256 characters).
