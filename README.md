# Romail

A fast, keyboard-first mail client for Gmail on macOS, written in Rust with
[GPUI](https://github.com/zed-industries/gpui). Mail is cached in a local
SQLite database, so the inbox is on screen before any network work starts
and every action applies instantly and syncs in the background.

- Several accounts, a unified inbox, per-account tags and colours. An
  account connects with its address and an app password (IMAP + SMTP, the
  default) or through the Gmail API with your own OAuth client
- Snooze, mute, send later, rich-text compose, an Outbox with retry,
  unsubscribe and block, Gmail filters and the vacation responder,
  contacts, customisable shortcuts
- Labels with colours, nested labels, and shared labels across accounts
- Full-text search locally, Gmail search on the server
- Built-in AI (summaries, reply drafts, triage, natural-language search)
  through [Roder](https://roder.sh), sandboxed
- A built-in MCP server so agents can read and manage mail, with in-app
  approval for sending and deleting
- macOS notifications with actions, a Dock badge, a desktop widget
- One-time sign-in codes: detected in new mail, copied to the clipboard,
  shown in a popup under the notch

Everything in this repository was tested against mock servers (a mock Gmail
API and a mock IMAP/SMTP server). See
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

`scripts/bundle.sh` builds the release binaries, copies the app icon
(`assets/app-icon/AppIcon.icns`) and the bundled art, writes `Info.plist`, builds the widget extension and its reload bridge into
the bundle, copies the `romail-mcp` bridge and the clipboard watchdog next to the app
binary and signs everything ad-hoc. `scripts/bundle.sh --help` lists the options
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

Demo mode starts a mock Gmail API server and a mock IMAP/SMTP server inside
the process. Two accounts sign in through the real OAuth flow (only the
browser step is answered automatically) and a third, "Side project",
connects with an app password over IMAP and SMTP with TLS, exactly as the
add-account form does. All three run on the real sync, SQLite and outbox
code. The demo also has two snoozed conversations, a message scheduled for
tomorrow morning, a refused send waiting in the Outbox (Retry sends it), two
Gmail filters and newsletters that can be unsubscribed from. Nothing leaves
the machine. Its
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
| `--offline` | Show the cache only: no sync, no MCP server |
| `--startup-trace` (`=exit` to quit afterwards) | Print the time of every start-up stage up to the first painted page |
| `--perf-report <S>` | Move through the list for S seconds from the moment the window opens, print the frame build times, quit |

## Use it with Gmail

### With an app password (the default)

1. Turn on 2-Step Verification for the Google account, then create an app
   password at <https://myaccount.google.com/apppasswords>.
2. In Romail: add an account, enter the address and the 16-letter app
   password (spaces are fine).

Romail tests the connection before it saves anything and names what is
wrong: wrong password, an ordinary password where an app password is
needed, IMAP switched off (by you, or by a Workspace administrator), server
unreachable, or a certificate that cannot be trusted. Connections are
IMAP over TLS on 993 and SMTP over TLS on 465; certificate validation
cannot be switched off and there is no plaintext fallback. The app password
is kept in the macOS Keychain and nowhere else: not in `config.toml`, not in
the log, not in anything an agent or the widget can read.

New mail arrives by IMAP IDLE. Gmail's labels, stars and search syntax work
over IMAP (`X-GM-LABELS`, `X-GM-RAW`). Server-side filters and the vacation
responder need the Gmail API; an IMAP account says so where those settings
would be, and blocking a sender still works locally.

### With the Gmail API and your own OAuth client

Romail ships no Google credentials. You create an OAuth client in your own
Google Cloud project and give Romail its id and secret:

1. Open <https://console.cloud.google.com/>, create a project.
2. *APIs & Services → Library*: enable the **Gmail API**.
3. *APIs & Services → OAuth consent screen*: user type *External*, fill in
   the app name and your address, add the scope
   `https://www.googleapis.com/auth/gmail.modify` (and
   `https://www.googleapis.com/auth/gmail.settings.basic` for filters and
   the vacation responder), and add every Gmail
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
changes. Unsubscribing always asks. One-time codes are withheld from agents
unless you enable them. The 34 tools cover reading, search, labels, drafts
and sending, snooze, mute, the outbox, scheduled sends, filters and
contacts.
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
  the clipboard still holds the code; a small helper process clears it even
  if Romail crashes or is killed first), shown in a popup under the notch (or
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
| `z` | Undo the last action (archive, trash, label, send within the undo window) |
| `c`, `r`, `a`, `f` | Compose, reply, reply all, forward |
| `shift-r` | Reply inline, under the conversation |
| `h`, `m` | Snooze, mute |
| `cmd-shift-enter` | Send later |
| `g o`, `g c` | Outbox, contacts |
| `cmd-p` | Print the conversation |
| `cmd-enter`, `escape` | Send, close |
| `/`, `cmd-k` | Search, command palette |
| `g i`, `g s`, `g d`, `g l` | Go to Inbox, Starred, Drafts, a label |
| `cmd-1` … `cmd-9`, `cmd-0` | Switch to an account, all accounts |
| `tab` | Move between sidebar, list and reader |
| `left` / `right` | Collapse / expand a nested label in the sidebar |
| `cmd-j` | AI panel |
| `cmd-shift-v` | Copy the last one-time code |
| `cmd-,` | Settings |

## What was verified, and what was not

State at the last full check (Apple silicon, release build, mock Gmail API
server and mock IMAP/SMTP server; **no real Google account was ever used**,
so nothing here is a statement about real Gmail):

- `cargo test --workspace`: 56 test binaries, 1201 tests, 0 failed, 0 ignored. `cargo clippy --workspace
  --all-targets` and `cargo fmt --check` are clean.
- End-to-end on the app's real service stack against the mock servers
  (`crates/romail-app/tests/e2e_*.rs`):
  - an IMAP account: added with an app password (also with spaces), every
    failure named (wrong password, app password required, IMAP off, IMAP off
    by the administrator, unreachable, untrusted certificate), the password
    only in the secret store and removed with the account; first sync, then
    a restart from the cache with the server down; new mail through IDLE
    with a sign-in code reaching the clipboard; archive, label, star, read,
    trash and back; compose, reply, send over SMTP, drafts; snooze with a
    label other clients see, waking after a restart; local search and
    `X-GM-RAW` search; changes made offline replayed once; an IMAP account
    and a Gmail API account sharing a label;
  - the features: snooze and waking after a restart, a scheduled message
    sent once after a restart and one cancelled, mute, one-click unsubscribe
    reaching the mock endpoint only when asked (and refused over plain
    http), block creating a Gmail filter, filter create/list/delete,
    vacation update, rich text arriving as `multipart/alternative` with
    escaped, script-free HTML, older mail downloading in the background
    alongside new mail and resuming after a restart, a refused change listed
    in the Outbox and retried, a rebound shortcut read back from
    `config.toml` and in effect, the clipboard watchdog armed around a
    copied code and cleared on quit;
  - an MCP client speaking stdio to the `romail-mcp` bridge binary, which
    reaches the running app's services: tools listed, a conversation read
    with its code withheld, snooze applied and synced, a send declined in
    the app.
- A bundle signed with a Developer ID (hardened runtime, App Group
  entitlement, not notarised) was built with `scripts/bundle.sh --team-id
  --sign` and launched in demo mode: three accounts including the IMAP one,
  the MCP server listening, a clean quit on SIGTERM. Gatekeeper reports it
  as "Unnotarized Developer ID", as expected.
- **Not seen live this round:** a system notification on screen (macOS
  shows the permission prompt once; it was not answered), the widget placed
  on a desktop, the print panel, the system accent colour and Reduce
  Transparency / Increase Contrast changing while the app runs, and a
  one-time code on the real clipboard being cleared by the watchdog after a
  kill (covered by the platform crate's tests with a real helper process).
  In `docs/screenshots`, `inbox`, `palette`, `reply`, `search` and
  `settings` were recaptured from this build in demo mode; `code-mail`,
  `edit-draft`, `notch-code` and `small-window` predate this round's theme.
- Roder was exercised live in an earlier round (summaries, questions,
  cancel, and two prompt-injection runs that ran no tool) with Roder 0.7.6;
  not repeated.

Measured on a cache of 54,004 conversations / 89,442 messages (126 MB
database), three accounts, release build, machine in normal use:

| What | Measured | Target in ARCHITECTURE.md |
| --- | --- | --- |
| Process start to the first display frame carrying inbox rows (`--offline --startup-trace=exit`, 10 runs) | 212 - 334 ms, median 278, 9 of 10 under 300 (before this round's work: 278 - 437 ms in 3 runs, 335 - 450 ms in the round before) | 300 ms |
| ... of which: first page built into the first frame | at 118 - 210 ms | |
| Frame build time moving through the list with the overlay on (whole window rebuilt every frame), no sync running, 2,424 frames | median 1.7 ms, p95 3.2, p99 4.8, max 17.3 (4 frames over 8.3) | 8.3 ms |
| The same during the first sync and the download of older mail for three accounts, mock servers in the same process, 3 runs of about 3,630 frames | median 2.2 - 2.3 ms, p95 4.9 - 5.4, p99 7.7 - 8.3, max 15.8 - 22.1 (24 - 35 frames over 8.3, 0 - 3 over 16.7) | 8.3 ms |

Where a cold start goes (median of the 10 runs): 14 ms before `main`,
16 ms opening the database and composing the services, 47 ms creating the
AppKit application (GPUI's platform set-up), 15 ms to
`applicationDidFinishLaunching`, 2 ms for Romail's own set-up, 55 ms
creating the window, under 1 ms building the views with the prefetched
page, then about 117 ms (81 - 139) until the first display-link frame, the
one that puts the already built page on screen. What changed: the first page and the accounts are read
on a background thread while AppKit starts and are in the very first frame
(before, the first frame was empty and the page followed 40 to 150 ms
later); the menu bar is built after the window opens; the sync workers, the
MCP server and the search for Roder wait for the first page. The remaining
time is AppKit, GPUI window creation and the window server.

The long frames during a sync were sampled: the main thread spends its time
in ordinary layout and paint (opening a conversation while the overlay
forces full rebuilds), 3% in handling sync events; they come from the three
sync workers and the in-process mock servers competing for the CPU, not
from work on the UI thread. One real cost was removed anyway: a list
refresh that finds the same rows no longer rebuilds them.

Figures from the round before, not re-measured: opening a conversation
median 0.3 ms (max 13); local search 2 - 24 ms for selective words, 80 - 130
ms for one or two letters or a very common word (target 30 ms: **missed**);
idle CPU under 0.01 s per minute; memory 82 MB after start, 231 MB after
heavy navigation.

Store micro-benchmarks (`cargo bench -p romail-store`, 100k messages): inbox
first page 0.25 - 0.33 ms, open database plus first page 1.1 ms, typical
search word 1.9 ms, worst-case common word 9.5 ms, local archive 0.16 ms.

Opening a very large HTML mail was not re-timed after the reader was
virtualised; a test asserts that a 20,000-paragraph body builds fewer than
200 rows per frame.

## How it is built

[ARCHITECTURE.md](ARCHITECTURE.md) describes the design and the contracts
between the crates:

| Crate | Role |
| --- | --- |
| `romail-core` | Types and traits everything else agrees on |
| `romail-store` | SQLite cache (WAL, FTS5), outbox, settings |
| `romail-gmail` | OAuth, Gmail REST, the backend-neutral sync engine and outbox worker, mock Gmail server |
| `romail-imap` | IMAP + SMTP backend (IDLE, Gmail extensions, app passwords, XOAUTH2), mock IMAP/SMTP server |
| `romail-ai` | Roder engine, prompts, sandboxing |
| `romail-mcp` | MCP server and the `romail-mcp` stdio bridge |
| `romail-platform` | Notifications, clipboard and its watchdog, notch popup, widget snapshot, Keychain, signals, sleep/wake/power observers, printing |
| `romail-app` | The GPUI application; `src/integration` wires the rest together |

`crates/romail-app/UI_GUIDE.md` covers the views,
`crates/romail-platform/PLATFORM.md` the macOS findings behind signing and
the widget, `apple/` holds the Swift sources of the widget.

## Limitations

- **Never run against real Gmail.** No Google account was available while
  this was built. OAuth, the Gmail API, IMAP (including Gmail's extensions
  and its error texts for app passwords and disabled IMAP), SMTP, sync,
  sending and search are tested against mock servers that follow the
  documented behaviour; differences from the real service are likely to
  surface on first contact.
- Nothing is notarised. `scripts/bundle.sh` signs ad-hoc by default and with
  a Developer ID and an App Group when given `--team-id` and `--sign`; such
  a build was made and launched locally, never distributed.
- HTML mail is converted to styled text. Remote images are never loaded and
  there is no way to turn them on; inline images are listed as attachments.
- Gmail API accounts have no push: new mail is found by polling Gmail's
  history, quickly while you use the app and rarely when it sits idle or
  the Mac runs on battery. IMAP accounts get new mail through IDLE.
- The first sync downloads the newest conversations and the app is usable
  at once; older mail follows in the background (a year by default, per
  account in Settings, with pause and "everything"). Mail older than the
  chosen range is found through search, which also asks the server.
- Snooze and send later are kept by Romail: a snoozed conversation carries
  a `Romail/Snoozed` label on the server and comes back when Romail runs at
  or after its time; a scheduled message leaves when Romail runs at or
  after its time. With Romail closed, neither happens.
- The MIME code is not one module: reading differs by source (the Gmail
  API returns a parsed JSON tree, IMAP returns BODYSTRUCTURE and raw
  parts), so each backend has its own reader on the same parser
  (`mail-parser`) and the same header rules in `romail-core`. Building
  outgoing mail and sanitising and rendering HTML exist once
  (`romail-gmail`) and serve both.
- Accessibility: the window has a macOS accessibility tree (VoiceOver,
  Accessibility Inspector, Voice Control). Readable and operable: the
  sidebar, the conversation list (each row says unread/starred state,
  people, subject, snippet, date and labels), the reader (subject, one
  heading per message, the text, links, attachments), the composer's
  fields and buttons, search, the command palette, pickers, settings,
  the shortcuts list, adding an account and the first-run screens. New
  mail and every notice in the window are spoken; when a one-time code is
  copied, Romail says that a code was copied, never the code. Limits: no
  context menus through accessibility (use the palette, `cmd-k`); a link
  in a message is offered as a link for its whole paragraph; formatting
  inside the message editor is not described; the notch popup is not in
  the tree. This was checked by reading the tree and pressing elements
  through the accessibility API, not yet in a full VoiceOver session by a
  person.
- Drafts made in another Gmail client can be edited and sent (`Edit draft`
  in the conversation, or `enter` in Drafts); their formatting is reduced to
  plain text when they are saved from Romail.
- The window can be as small as 560 x 400. Below about 1000 points wide it
  shows fewer panes (the one with keyboard focus and what fits beside it);
  `tab` / `shift-tab`, `enter` and `escape` move between them.
- Rich text is bold, italic, underline, strikethrough, links, lists, quotes
  and code; no inline images, fonts or colours.
- The widget refreshes when Romail writes a new snapshot; with Romail closed
  it shows the last state.
- A change that the server keeps refusing is given up after 15 minutes and
  8 attempts, undone locally and listed in the Outbox with Retry and
  Discard. Being offline or rate-limited never gives up.
- Protection against sending a message twice after a lost answer relies on
  Gmail keeping the Message-ID Romail sets and finding it by
  `rfc822msgid:` search; this was only checked against the mock server.
- Mail nested more than 256 HTML elements deep is shown as plain text.
- One-click unsubscribe is sent only to `https` targets, without cookies,
  and only after you confirm; it was exercised against the mock endpoint
  only.
- Printing (`cmd-p`) hands sanitised HTML to the system print panel; the
  panel was not operated during testing.
- macOS only (14+), tested on Apple silicon.
