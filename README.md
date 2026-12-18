# Romail

A fast, keyboard-first Gmail client for macOS, written in Rust with
[GPUI](https://github.com/zed-industries/gpui), with a local SQLite cache and
built-in AI through [Roder](https://roder.sh).

Status: foundation. See [ARCHITECTURE.md](ARCHITECTURE.md) for the design,
the contracts between crates, the GPUI cheat-sheet and the default keymap.

```sh
cargo run -p romail-app            # opens the three-pane shell (placeholder data)
cargo test --workspace
```

Google OAuth credentials are never bundled: supply your own Desktop-app OAuth
client id/secret in `~/Library/Application Support/Romail/config.toml`
(`[google] client_id`, `client_secret`) or via `ROMAIL_GOOGLE_CLIENT_ID` /
`ROMAIL_GOOGLE_CLIENT_SECRET`.
