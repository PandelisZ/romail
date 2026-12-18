# Romail

A fast, keyboard-first Gmail client for macOS, written in Rust with
[GPUI](https://github.com/zed-industries/gpui). Mail is cached in a local
SQLite database, so the inbox is on screen before any network work starts
and every action applies instantly and syncs in the background.

- Several Gmail accounts, a unified inbox, per-account tags and colours
- Labels with colours, nested labels, and shared labels across accounts
- Full-text search locally, Gmail search on the server
- Built-in AI (summaries, reply drafts, triage, natural-language search)
  through [Roder](https://roder.sh), sandboxed
- A built-in MCP server so agents can read and manage mail, with in-app
  approval for sending and deleting
- macOS notifications with actions, a Dock badge, a desktop widget
- One-time sign-in codes: detected in new mail, copied to the clipboard,
  shown in a popup under the notch

Everything in this repository was tested against a mock Gmail server. See
[Limitations](#limitations) before pointing it at a real account.

![Romail](docs/screenshots/inbox.png)

## Build

Requirements: macOS 14 or later, the Rust toolchain named in
`rust-toolchain.toml` (installed by `rustup` on first build), Xcode command
line tools (`xcode-select --install`) for the widget and for signing.

```sh
cargo build --release              # target/release/romail
cargo test --workspace             # unit, view and end-to-end tests
scripts/bundle.sh                  # dist/Romail.app
```

`scripts/bundle.sh` builds the release binaries, draws a placeholder icon,
writes `Info.plist`, builds the widget extension and its reload bridge into
the bundle, copies the `romail-mcp` bridge next to the app binary and signs
everything ad-hoc. `scripts/bundle.sh --help` lists the options
(`--team-id`, `--sign`, `--version`, `--build`, `--no-widget`,
`--register`).

Notifications, the widget and the `romail://` link scheme need the bundled
app: macOS ties all three to a bundle identifier. The bare binary from
`cargo run` works for everything else and says so in the log.

## Try it without a Google account: demo mode

```sh
cargo run --release -p romail-app -- --demo
# or
open dist/Romail.app --args --demo
```

Demo mode starts a mock Gmail server inside the process and signs three
accounts in to it through the real OAuth, sync, SQLite and outbox code; only
the browser step is answered automatically. Nothing leaves the machine. Its
data lives in a `demo` folder inside the data directory and is rebuilt on
every start, apart from your real cache.

| Option | Effect |
| --- | --- |
| `--demo-threads <N>` (or `ROMAIL_DEMO_THREADS`) | Conversations per account, default 300 |
| `--demo-code-after <S>` | Deliver a sign-in code mail after S seconds, to see the code popup |
| `--mcp` | Turn the MCP server on for this run |
| `--data-dir <DIR>` | Keep the database and settings somewhere else |
| `--dark`, `--light`, `--window-size 1440x900` | Appearance |
| `--keys "j j enter"` | Type keystrokes after start-up |

## Use it with Gmail

Romail ships no Google credentials. You create an OAuth client in your own
Google Cloud project and give Romail its id and secret:

1. Open <https://console.cloud.google.com/>, create a project.
2. *APIs & Services → Library*: enable the **Gmail API**.
3. *APIs & Services → OAuth consent screen*: user type *External*, fill in
   the app name and your address, add the scope
   `https://www.googleapis.com/auth/gmail.modify`, and add every Gmail
   address you want to use under *Test users* (while the app is in
   "Testing", only test users can sign in, and Google expires their sign-in
   after seven days).
4. *APIs & Services → Credentials → Create credentials → OAuth client ID*,
   application type **Desktop app**. Copy the client id and client secret.
5. Give them to Romail in one of three ways:
   - in the app: Settings (`cmd-,`) → Accounts, or the first-run screen;
   - in `~/Library/Application Support/Romail/config.toml`:

     ```toml
     [google]
     client_id = "1234-abc.apps.googleusercontent.com"
     client_secret = "GOCSPX-..."
     ```
   - in the environment: `ROMAIL_GOOGLE_CLIENT_ID`,
     `ROMAIL_GOOGLE_CLIENT_SECRET`.
6. Add an account. Your browser opens Google's consent page; Romail listens
   on `127.0.0.1` for the answer (PKCE, loopback redirect). Refresh tokens go
   to the macOS Keychain, never to a file or the log.

## AI with Roder

Install [Roder](https://roder.sh) and sign it in to a model provider.
Romail looks for the binary at `~/.local/bin/roder`, then on `$PATH`; set
`[ai] roder_path` (or `ROMAIL_RODER_PATH`) for another place and `[ai] model`
(or `ROMAIL_AI_MODEL`) to pick a model. `cmd-j` opens the panel; without
Roder it explains what is missing.

Mail is untrusted input. Romail runs `roder exec` in an empty temporary
directory with approvals denied and no bypass mode, and passes mail text
inside delimiters that mark it as data. One-time codes are redacted before
any text reaches Roder.

## Agents (MCP)

Settings → Agents turns on a local MCP server (off by default; `--mcp` turns
it on for one run). It listens on `127.0.0.1` only, requires a bearer token
kept in the Keychain, rejects browser origins, rate-limits, and records every
call in an audit list. Sending, trashing and deleting labels ask for
approval in the app unless you change that; read-only mode refuses all
changes. One-time codes are withheld from agents unless you enable them.
The settings page offers ready-made client snippets for the HTTP endpoint
and for the `romail-mcp` stdio bridge inside the app bundle.

## Notifications, codes, widget

- **Notifications** arrive for new mail that reached the inbox while Romail
  was running (never for the first download), with Archive, Mark as Read and
  Reply actions. Per-account and per-label rules, quiet hours and a per-sync
  limit are in Settings → Notifications. macOS asks for permission when the
  first account is added.
- **One-time codes** in new mail are copied to the clipboard (marked as
  concealed, so clipboard managers skip them, and cleared after a while if
  the clipboard still holds the code), shown in a popup under the notch (or
  at the top of the screen on Macs without one), and announced with a
  notification that does not contain the code unless you ask for that.
  `cmd-shift-v` copies the last code again. Codes are never logged, never
  sent to Roder, never shown in the widget.
- **Widget**: after `scripts/bundle.sh` and one launch of the app from
  `/Applications` (or `scripts/bundle.sh --register`), "Romail" appears in
  the widget gallery in small, medium and large sizes.

## Keys

`?` lists every shortcut in the app and `cmd-k` opens the command palette,
which also shows them. The essentials:

| Keys | Action |
| --- | --- |
| `j` / `k`, `enter` or `o`, `u` | Next / previous, open, back to the list |
| `e`, `#`, `s`, `shift-u` | Archive, trash, star, mark unread |
| `l`, `v` | Label as…, move to… |
| `x` | Select (then act on all selected) |
| `c`, `r`, `a`, `f` | Compose, reply, reply all, forward |
| `cmd-enter`, `escape` | Send, close |
| `/`, `cmd-k` | Search, command palette |
| `g i`, `g s`, `g d`, `g l` | Go to Inbox, Starred, Drafts, a label |
| `cmd-1` … `cmd-9`, `cmd-0` | Switch to an account, all accounts |
| `tab` | Move between sidebar, list and reader |
| `left` / `right` | Collapse / expand a nested label in the sidebar |
| `cmd-j` | AI panel |
| `cmd-shift-v` | Copy the last one-time code |
| `cmd-,` | Settings |

## How it is built

[ARCHITECTURE.md](ARCHITECTURE.md) describes the design and the contracts
between the crates:

| Crate | Role |
| --- | --- |
| `romail-core` | Types and traits everything else agrees on |
| `romail-store` | SQLite cache (WAL, FTS5), outbox, settings |
| `romail-gmail` | OAuth, Gmail REST, sync engine, outbox worker, mock server |
| `romail-ai` | Roder engine, prompts, sandboxing |
| `romail-mcp` | MCP server and the `romail-mcp` stdio bridge |
| `romail-platform` | Notifications, clipboard, notch popup, widget snapshot, Keychain |
| `romail-app` | The GPUI application; `src/integration` wires the rest together |

`crates/romail-app/UI_GUIDE.md` covers the views,
`crates/romail-platform/PLATFORM.md` the macOS findings behind signing and
the widget, `apple/` holds the Swift sources of the widget.

## Limitations

- **Never run against real Gmail.** No Google account was available while
  this was built. OAuth, sync, sending and search are tested against a mock
  server that follows Gmail's documented behaviour; differences from the
  real service are likely to surface on first contact.
- Ad-hoc signed builds only. A Developer ID build with an App Group for the
  widget is scripted (`--team-id`, `--sign`) but untested, and nothing is
  notarised.
- HTML mail is converted to styled text. Remote images are never loaded and
  there is no way to turn them on; inline images are listed as attachments.
- No push: new mail is found by polling Gmail's history (every 30 seconds by
  default).
- The first sync downloads the newest 5,000 conversations of each account
  (`[sync] initial_sync_max_threads` in `config.toml`; `0` means the whole
  mailbox). Older mail is not in the local cache: it is found through
  search, which also asks Gmail, and is cached once opened. The 100k-message
  figures in ARCHITECTURE.md are measured on a seeded database, not on a
  mailbox downloaded with the default limit.
- No accessibility tree: the pinned GPUI revision does not expose one, so
  VoiceOver cannot read the window. Everything is reachable from the
  keyboard, but the app is not usable with a screen reader.
- Drafts made in another Gmail client can be edited and sent (`Edit draft`
  in the conversation, or `enter` in Drafts); their formatting is reduced to
  plain text when they are saved from Romail.
- The window can be as small as 560 x 400. Below about 1000 points wide it
  shows fewer panes (the one with keyboard focus and what fits beside it);
  `tab` / `shift-tab`, `enter` and `escape` move between them.
- Composing is plain text. No rich text, no inline images, no send-later.
- The reply composer opens as an overlay, not inline under the conversation.
- The widget refreshes when Romail writes a new snapshot; with Romail closed
  it shows the last state.
- macOS only (14+), tested on Apple silicon.
