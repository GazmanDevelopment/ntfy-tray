# ntfy-tray

A small Windows tray app for [ntfy](https://ntfy.sh). It sits in the notification area, subscribes to as many topics as you like on as many servers as you like (ntfy.sh or your own), and shows each message as a native Windows toast. Written in Rust.

I built it to get alerts from apps running on my home server onto my PC without opening a browser tab.

## Features

- Many servers, many topics, one connection per server. Add or remove topics from the window.
- Native toasts with title, message, priority sound and "view" action buttons. Priority 5 stays on screen until dismissed.
- Per-topic minimum priority: lower messages still go to the history but don't pop a toast.
- Message history on disk, with unread counts and a tray icon that shows unread, problem and paused states.
- Reconnects on its own with backoff, and resumes from the last message it saw so nothing is missed while the PC sleeps.
- Token or username/password sign-in for protected servers. Secrets go to Windows Credential Manager.
- Closing the window hides it. Left-click the tray icon to bring it back. Right-click for Open, Pause notifications and Quit.
- Starts with Windows (hidden in the tray) by default. Untick it in Settings and it stays off.
- Only one copy runs at a time.

## Security notes

- Tokens and passwords are stored in Windows Credential Manager, never in the settings file, the history or the logs.
- Logs hold counts and error kinds only. They never contain message text, titles, topic names or addresses.
- Click and action links open only if they are `http` or `https`. Other schemes (`file:`, `ms-msdt:` and so on) are dropped.
- Redirects are not followed, so a server can't bounce your sign-in to another host.
- Message text is cleaned (control and bidirectional override characters removed, lengths capped) before it is shown or stored.
- Sign-in over plain `http` is allowed but shows a warning.
- The only thing written outside its own folders is one registry key, `HKCU\Software\Classes\AppUserModelId\GazmanDevelopment.NtfyTray`, which gives the toasts their name and icon. Separately, "Start with Windows" adds one value, `NtfyTray`, to your own `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` key (no admin rights). The Settings checkbox removes it. Debug builds never write it.

## Build

You need the Rust toolchain (stable, MSVC) on Windows 10 or 11.

```
cargo build --release
```

The program is `target\release\ntfy-tray.exe`. It is a single file with no installer.

```
cargo test
cargo clippy --all-targets -- -D warnings
```

## Run

Start `ntfy-tray.exe`, open the Servers tab, add a server and its topics, then press Apply. Use "Send test message" to check the whole path.

Command line:

| Option | Effect |
| --- | --- |
| `--minimized` | Start hidden in the tray (only if a server is configured) |
| `--tab=messages` / `servers` / `settings` | Open on that tab |

Files:

- Settings: `%APPDATA%\ntfy-tray\config\config.toml`
- History, state and logs: `%LOCALAPPDATA%\ntfy-tray\`
- Set `NTFY_TRAY_HOME` to a folder to keep everything under it instead. Useful for testing.

Example settings (the window writes this for you):

```toml
[general]
keep_history = true
history_limit = 500

[[server]]
id = "0a1b2c3d"
name = "Home server"
url = "https://ntfy.example.invalid"
auth = "token"          # none, token or basic. The secret is in Credential Manager.
enabled = true

[[server.topics]]
name = "backups"
enabled = true
min_priority = 3
```

## Licence

MIT
