# Configuring MFA (TOTP or Password)

Discord requires Multi-Factor Authentication (`code: 60003`) before letting any account change a server's vanity URL. DVP handles this automatically using either a 2FA TOTP secret key (recommended) or your account password.

## TOTP vs. Password

Both options work in `config.toml`:

- **`totp_secret` (Recommended)**: Generates 6-digit codes locally using RFC 6238 (HMAC-SHA1). Works on every server, including servers with "2FA Requirement for Moderation" enabled, and avoids Discord's occasional `60008` ("Password does not match") rejections on `/mfa/finish`.
- **`password`**: Works fine for most accounts that do not have 2FA enabled on a server without the 2FA moderation requirement. Just drop your password in `config.toml` and you are done.

If both `totp_secret` and `password` are set, DVP uses TOTP whenever Discord offers it.

> [!CAUTION]
> Keep `totp_secret` and `password` private. Do not commit `config.toml` to Git or paste it anywhere public. DVP computes TOTP codes locally and scrubs the derived key material from memory on drop.

## Setting up `totp_secret`

You need the 16+ character Base32 setup key (like `JBSWY3DPEHPK3PXP` or `ABCD EFGH IJKL MNOP`), not the rotating 6-digit code.

### If 2FA is not enabled yet

1. Open Discord and go to **User Settings -> My Account**.
2. Under **Password and Authentication**, click **Enable Authenticator App** and enter your password.
3. On the QR code screen, click **"Or enter this key manually"** / **"Copy Discord Auth Key"** and save that Base32 key.
4. Scan the QR code (or paste the same key) into your own authenticator app (2FAS, Ente Auth, Aegis, Google Authenticator, etc.) so you do not lock yourself out of your account.
5. Enter the 6-digit code from your authenticator app into Discord to finish setup, and save your backup codes.

### If 2FA is already enabled

Discord does not show your existing setup key again after activation. You can either:

- Export the Base32 secret from your authenticator app (Ente Auth, 2FAS, Aegis, and Bitwarden all let you view it).
- Remove Authenticator App in **User Settings -> My Account** and re-enable it following the steps above to get a fresh key.

## Adding it to `config.toml`

Under `[vanity]`:

```toml
[vanity]
code = "myserver"
mode = "audit"
totp_secret = "ABCD EFGH IJKL MNOP"
password = ""
```

Spaces, hyphens (`-`), padding (`=`), and letter casing are ignored. DVP validates `totp_secret` at startup and exits with an error if the key is malformed or shorter than 16 Base32 characters.

## Check your system clock

TOTP runs on 30-second UTC windows. If your machine or VPS clock drifts by more than a few seconds, Discord will reject valid-looking codes.

- **Linux (systemd)**: run `timedatectl status` and check `System clock synchronized: yes`.
- **Windows**: go to **Settings -> Time & language -> Date & time**, turn on **Set time automatically**, and click **Sync now**.
- **Android (Termux)**: keep **Automatic date & time** enabled in Android settings.
