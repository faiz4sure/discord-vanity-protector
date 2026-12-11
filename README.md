# Discord Vanity Protector (DVP)

A Discord vanity URL protector written in Rust. DVP watches your server over the Discord Gateway, reverts unauthorized vanity changes as soon as they happen, and bans or kicks the account that touched it.

DVP impersonates Discord Web on Windows (Chrome 157 TLS/HTTP2 profile, browser headers, `zlib-stream` gateway compression, and live web build metadata) rather than talking like a generic HTTP script.

## What it does

- **Fast vanity reversion**: restores your vanity URL when someone unauthorized changes or removes it, with a 270-second in-memory MFA token cache.
- **TOTP (recommended) and password MFA**: handles Discord's `60003` MFA challenge automatically using either a local 2FA TOTP secret key (recommended) or your account password.
- **Concurrent punishment**: bans or kicks the attacker in parallel with the vanity revert.
- **No Rust toolchain needed to run**: run a pre-compiled binary straight from [Releases](https://github.com/faiz4sure/discord-vanity-protector/releases), or launch with Python, Node.js, or Bun and the runner pulls the native library for your OS automatically.
- **Background token monitor**: periodically checks `[selfbot]` token against `/users/@me` and fires a webhook alert if it dies.
- **Reconnect and resume**: handles Gateway drops, zombie sockets, and session resumes without manual restarts.

## Quick start

### Option 1: Pre-compiled binary (easiest)

No Git, Rust, Python, or Node.js required.

1. Download the binary for your platform from [Releases](https://github.com/faiz4sure/discord-vanity-protector/releases) (`dvp-windows-x86_64.exe`, `dvp-linux-x86_64`, `dvp-linux-aarch64`, `dvp-macos-aarch64`, or `dvp-macos-x86_64`).
2. Download [`config.toml`](config.toml) into the same folder as the binary and fill in your token, server ID, vanity code, and MFA credentials (`totp_secret` or `password`).
3. Run the binary from that folder:

```bash
# Windows (PowerShell / Command Prompt)
.\dvp-windows-x86_64.exe

# Linux / macOS
chmod +x dvp-linux-x86_64
./dvp-linux-x86_64
```

### Option 2: Clone and run with a script runner or Cargo

```bash
git clone https://github.com/faiz4sure/discord-vanity-protector.git
cd discord-vanity-protector
```

Edit `config.toml` (every option is commented inside the file), then run with whichever runtime you already have installed:

```bash
# Python
python3 main.py

# Node.js
npm install && node index.js

# Bun
bun run bun.ts

# Build and run with Cargo
cargo run --release
```

## Protection modes

Set `mode` under `[vanity]` in `config.toml`:

- `audit` (recommended): listens to `GUILD_AUDIT_LOG_ENTRY_CREATE` so it already knows who changed the vanity, then reverts and punishes in parallel.
- `normal`: listens to `GUILD_UPDATE`, fetches the audit log over REST to find the executor, then reverts and punishes.
- `fast`: reverts immediately on `GUILD_UPDATE` without waiting for audit logs or punishing anyone.

## Docs

- [MFA Setup (TOTP & Password)](docs/2FA.md): configuring `totp_secret` (recommended) or `password` for automatic MFA.
- [Architecture & Pipeline](docs/ARCHITECTURE.md): engine flow and module breakdown.
- [Building from Source](docs/BUILD.md): compiler flags and cross-compilation.
- [Android (Termux) Guide](docs/ANDROID.md): running DVP on Android.
- [Getting Your Token](docs/GET_TOKEN.md): how to grab your Discord account token.

## Support

Hit a bug or weird Discord edge case? Drop by the support server or open an issue:

- Discord: [https://discord.gg/nreK8UQwHW](https://discord.gg/nreK8UQwHW)
- GitHub Issues: open an issue in this repo.

## Disclaimer

This is built for protecting your own server's vanity URL, not for messing with anyone else's. Automating user accounts is against Discord's Terms of Service, so use it at your own risk. If Discord decides to lock or ban your account, that is on you.

## License

Licensed under the [GNU Affero General Public License v3.0](LICENSE).
