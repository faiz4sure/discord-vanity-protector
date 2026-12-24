# Getting a Discord Token Without Killing It

Discord binds each session token to the browser string that created it. DVP identifies itself as desktop Chrome. If you feed DVP a token from a browser that does not report Chrome, Discord revokes the token a couple of seconds after `READY` and logs you out with a `4003` followed by `4004`.

## Which browsers work

Use Google Chrome or Brave on Windows or Linux. Both report `Chrome` to Discord, so DVP accepts those tokens directly with `handoff = false`.

Do not use tokens directly from Edge, Firefox, Safari, Opera, Discord Desktop, PTB, Canary, Android, or iOS. If you paste one of those into `config.toml` with the default settings, Discord will invalidate the session.

If you only have a token from one of those other clients and do not want to log in through Chrome or Brave, set `handoff = true` under `[selfbot]` (covered below).

## Match `os` to the machine

Set `os` under `[selfbot]` to match the operating system where you pulled the token:

- Use `os = "windows"` (the default) for tokens extracted on Windows.
- Use `os = "linux"` for tokens extracted on Linux.

DVP validates `os` case-insensitively and rejects anything else at startup. macOS is not supported right now.

## Security basics

Your token grants full access to your Discord account. Do not share it, paste it into websites, or send it to anyone offering to optimize your server. DVP runs locally on your machine and only talks to Discord (plus any webhook URL you configure yourself).

## Method 1: Network tab (most reliable)

1. Open Chrome or Brave and go to `https://discord.com/app`.
2. Log in to the account.
3. Open DevTools with `F12` (or `Ctrl+Shift+I`).
4. Open the Network tab.
5. Type `api` in the filter box.
6. Click any server or channel so Discord fires a request.
7. Select a request to `discord.com/api/v9/...` such as `messages`, `ack`, or `@me`.
8. Open the Headers pane on the right, scroll to Request Headers, and copy the `authorization` value.

## Method 2: Local Storage

1. Open `https://discord.com/app` in Chrome or Brave and log in.
2. Open DevTools with `F12` and switch to the Application tab.
3. Expand Local Storage in the left sidebar and click `https://discord.com`.
4. If you do not see the `token` key, toggle the device toolbar with `Ctrl+Shift+M`.
5. Filter for `token`, then copy the value without the surrounding double quotes.

## Method 3: Console snippet

1. Open `https://discord.com/app` in Chrome or Brave and log in.
2. Open DevTools with `F12` and switch to the Console tab.
3. If Discord prints a pasting warning, type `allow pasting` and press Enter.
4. Paste this snippet and press Enter:

```javascript
(() => {
    window.dispatchEvent(new Event('beforeunload'));
    const iframe = document.createElement('iframe');
    iframe.style.display = 'none';
    document.body.appendChild(iframe);
    const raw = iframe.contentWindow.localStorage.getItem('token');
    iframe.remove();
    const os = navigator.userAgent.includes('Linux') ? 'linux' : 'windows';
    if (!raw) {
        console.error('[DVP] Token not found. Use Method 1 (Network tab).');
        return;
    }
    console.log({ token: raw.replace(/^"|"$/g, ''), os });
})();
```

5. Copy the printed `token` and set `os` to match.

## Configuring `config.toml`

Add the token and OS under `[selfbot]`:

```toml
[selfbot]
token = "YOUR_CHROME_OR_BRAVE_TOKEN"
os = "windows"
handoff = false
server_id = "123456789012345678"
```

## Using `handoff = true` for non-Chrome tokens

If your token came from Firefox, Edge, Opera, Safari, Discord Desktop, Android, or iOS, set `handoff = true` under `[selfbot]`. DVP will exchange it once at startup for a Chrome-bound session and cache it in `sessions.json`. See [docs/HANDOFF.md](HANDOFF.md) for setup, limits, and how the exchange works.

Using a Chrome or Brave token with `handoff = false` is still the cleanest path.
