# Discord Vanity Protector (DVP)

A Discord vanity URL protector written in Rust. DVP watches your server over the Discord Gateway, reverts unauthorized vanity changes as soon as they happen, and bans or kicks the account that touched it.

DVP impersonates Discord Web on Windows or Linux (Chrome 158 on Windows and Chrome 152 on Linux, HTTP/3 with HTTP/2 fallback, browser headers, `zlib-stream` gateway compression, and live web build metadata) rather than talking like a generic HTTP script.

## What it does

- Reverts unauthorized vanity URL changes or removals immediately, using a 300-second in-memory MFA token cache.
- Handles Discord's `60003` MFA challenge automatically with a local 2FA TOTP secret (recommended) or account password.
- Supports `os` (`"windows"` or `"linux"`) and optional auth `handoff` for non-Chrome tokens via [docs/HANDOFF.md](docs/HANDOFF.md).
- Bans or kicks the attacker in parallel with the vanity revert.
- Sends Discord webhook alerts on vanity incidents and fatal `4003`/`4004` Gateway authentication failures.
- Runs from pre-compiled binaries in [Releases](https://github.com/faiz4sure/discord-vanity-protector/releases) with no Rust toolchain needed, or via the Python, Node.js, or Bun runners that pull the native library automatically.
- Handles Gateway drops, zombie sockets, and session resumes without manual restarts.

## Quick start

Need help getting started? Click below for a step-by-step guide. It can help you set up DVP, keep it running, and fix common problems. You can ask questions in the language you prefer:

[![Setup with ChatGPT](https://custom-icon-badges.demolab.com/badge/Setup_with_ChatGPT-111111?style=for-the-badge&logo=openai&logoColor=white)](https://chatgpt.com/?q=Read%20https%3A%2F%2Fraw.githubusercontent.com%2Ffaiz4sure%2Fdiscord-vanity-protector%2Fmain%2Fassets%2Fllms.txt%20and%20guide%20me%20step%20by%20step%20through%20setting%20up%20Discord%20Vanity%20Protector%20(DVP).%20Start%20by%20asking%20me%20the%20onboarding%20questions%20from%20that%20guide.)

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

- [OS Profile & Auth Handoff](docs/HANDOFF.md): configuring `os` and `handoff` for Windows/Linux Chrome profiles and non-Chrome tokens.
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
