# CLAUDE.md

## Project
ntfy-tray: a Windows tray client for ntfy (https://ntfy.sh). Rust, Windows only. Subscribes to many topics on many servers, shows native toasts, keeps a local history.

## Non-negotiable rules
- No secrets, tokens, real topic names, server addresses or message text in the repo, logs, tests or screenshots. Use `example.invalid` and made-up topics.
- Tokens and passwords live only in Windows Credential Manager (`SecretStore`). Never in config, history or logs.
- Logs record counts and error kinds, never message text, titles, topic names or URLs. Reqwest errors go through `.without_url()`.
- Click and action URLs must pass `safe_web_url` (http/https only). Only `view` actions are kept.
- Topic names must pass `validate_topic` before they reach a request address, including topics read from a hand-edited config.
- Redirects are never followed (a redirect could carry the sign-in elsewhere).
- Unit tests make no real network calls. Use the in-process fake server in `stream.rs`.
- The only registry write is the notification name key (`HKCU\Software\Classes\AppUserModelId\GazmanDevelopment.NtfyTray`), which Windows needs to show the app name and icon on toasts. The one startup entry is the value `NtfyTray` in `HKCU\...\CurrentVersion\Run` (`src/autostart.rs`): on by default at first run, the Settings checkbox removes it. It is never written by a debug build or when `NTFY_TRAY_HOME` is set, and the command is always quoted.
- Set `NTFY_TRAY_HOME` to a scratch folder when running the app for testing, so a real profile is never touched.

## Commands
- Build: `cargo build`
- Test: `cargo test`
- Lint: `cargo clippy --all-targets -- -D warnings` and `cargo fmt --check`
- Run against a scratch profile: `NTFY_TRAY_HOME=<folder> cargo run -- --tab=servers`
