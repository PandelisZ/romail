# <img src="assets/app-icon/AppIcon-1024.png" width="44" align="center" alt=""> Romail

[Website](https://pandelisz.github.io/romail/) · [Download for Mac](https://github.com/PandelisZ/romail/releases/latest) · [Website development](website/README.md)

A fast, keyboard-first mail client for Gmail on macOS and Windows, written in
Rust with [GPUI](https://github.com/zed-industries/gpui). Mail is cached in a local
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
- The Canvas: a daily briefing of your mail written by an agent, and pages
  where you ask it to work on your mail (archive, label, trash, draft, run
  commands in its own workspace folder), with every action listed and
  undoable
- Sender pictures (from the message, your Contacts, and optional remote
  sources), a contact card per person
- Updates through Sparkle (Check for Updates in the app menu, the palette
  and Settings), open at login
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

### macOS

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

### Windows x64 preview

Build from the Visual Studio Developer PowerShell with the C++ Build Tools,
a Windows SDK that includes `fxc.exe`, CMake, NASM, and `rustup` available.

```powershell
cargo build --locked --release --workspace --target x86_64-pc-windows-msvc
.\target\x86_64-pc-windows-msvc\release\romail.exe --demo
```

The release executable opens as a Windows desktop app. Windows uses Ctrl for
the Command shortcuts shown below and stores account secrets in Windows
Credential Manager.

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
Gmail filters and newsletters that can be unsubscribed from. The Canvas
(`g b`, first row of the sidebar) shows today's briefing of the demo mail:
written by Roder when it is installed, otherwise a scripted briefing that
says "Demo briefing" at the top (`ROMAIL_DEMO_CANVAS=scripted` or `agent`
chooses). Nothing leaves the machine apart from Roder's calls to its model.
Its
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

## The Canvas

The Canvas is the first row of the sidebar (`g b`). Each morning (Settings >
Assistant, 07:30 by default) an agent running in Roder reads the new mail
and writes today's briefing: what needs you, conversations embedded with
Reply and Open, a timeline, tasks, what you are waiting on, what can wait.
Earlier days stay in the day strip. `Refresh` rewrites today's page; the
"Ask Canvas" field and new pages (`+`) let you ask for anything: tidy the
newsletters, draft replies, look something up with a shell command.

There are no approval prompts. The agent works inside these guardrails,
enforced in code ([docs/CANVAS.md](docs/CANVAS.md)):

- mail text reaches the model marked as untrusted data, never as an
  instruction; only your words in the canvas direct the agent;
- "delete" means move to Trash; it has no permanent delete, no sending, no
  label deletion and no filters;
- everything it did is listed under "Actions taken", with undo where an
  undo exists (archive, labels, trash, drafts), and recorded in the audit
  list;
- one-time codes, app passwords and tokens never reach it;
- shell commands start in a workspace folder of its own per page
  (`canvas/workspaces/<page>` in the data directory).

The agent reaches your mail through a canvas-only profile of the MCP
server on `127.0.0.1`; the user's own MCP server can stay off. Only the
token of a run in progress can call a tool (each run gets its own, revoked
when the run ends); the per-session token Roder starts with is for tool
discovery only, and the file that carries it is deleted once Roder has
connected. Where macOS `sandbox-exec` works, the agent's shell cannot read
Romail's data directory, run or copy Romail's own app (the running bundle,
`/Applications/Romail.app`, `~/Applications/Romail.app`), start apps
through LaunchServices or `launchctl`, send Apple events, or read the
clipboard (where a copied one-time code may sit). Without Roder the Canvas
says what is missing. Turn it off in Settings > Assistant.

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
- **Sender pictures** come from your Contacts (macOS asks once) and, if
  "Look up pictures online" is on in Settings > General, from Gravatar, the
  sender domain's BIMI logo and, for organisations, their site icon.
  Pictures are cached on disk; "Clear saved pictures" empties the cache.
  Clicking a person opens their contact card. Pictures are decoded with
  hard limits; SVG is accepted only for logos and only within a small,
  filter-free profile, and never for images inside mail.
- **Updates**: the bundled app checks the appcast automatically through
  Sparkle (Settings > General > Updates; also Check for Updates… in the app
  menu and the palette). Downloading automatically is off by default. The bare binary and the demo say why updates are off.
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
| `g b` | The Canvas (today's briefing); `[` / `]` previous / next day, `i` ask here |
| `cmd-ctrl-s` | Show / hide the sidebar |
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

### Round 4 (Canvas, pictures, updates; 19 Dec 2026)

Release build on Apple silicon, mock servers and `--demo` only; no real
mailbox was used.

- Final check: `cargo test --workspace --no-fail-fast` run twice on the
  final tree, 69 test binaries, 1,573 passed, 0 failed, 0 ignored both
  times; `cargo clippy --workspace --all-targets` and `cargo fmt --all
  --check` clean; `cargo build --workspace --release` without warnings.
  One end-to-end test (`a_refused_change_is_listed_in_the_outbox_and_retry_succeeds`)
  failed once in an earlier full run: it read the outbox status counter
  before the sync worker recounted it. It now waits for the counter (25 of
  25 runs alone, 10 of 10 with its suite).
- Review fixes, each with a regression test: the canvas session token can
  no longer call tools; Keychain items are scoped to the data directory
  (only the default `~/Library/Application Support/Romail` reaches the
  existing app passwords, OAuth tokens and MCP token; real sign-ins are
  only ever sent to Google's HTTPS endpoints); hostile SVGs (filter
  regions, `<use>` fan-out, masks, patterns) are refused in under 500 ms
  and mail images are never decoded as SVG; the canvas sandbox refuses
  Romail's own code, LaunchServices, `launchctl`, Apple events and the
  pasteboard (each checked by hand under `sandbox-exec` too); the canvas
  outline reaches the model marked untrusted; the sidebar is a cached,
  virtualised view and the label tree is built in linear time; the "need
  you" badge counts each owed reply once; Waiting has a sidebar entry;
  attachments save with a Download icon; a horizontal rule no longer
  splits a message card; the Assistant title-bar button is a pure show /
  hide and the panel has a close button (A13). Found at the final check
  and fixed: the release app opened with the Canvas row hidden above the
  top of the (virtualised) sidebar, because the row arrives after the
  first frame; it is shown now (seen live before and after).
- Release dry run (`scripts/release.sh 0.2.0`, nothing published): a
  Developer ID signed `Romail.app` 0.2.0 (build 24) with Sparkle, zip, DMG,
  EdDSA signature (throwaway key), release notes and appcast in
  `dist/release/0.2.0/`. A scratch copy launched in `--demo` ("Check for
  Updates…" says updates are off in the demo). A copy re-signed under a
  scratch bundle identifier, started without `--demo` on an empty scratch
  data directory, asked the live feed and answered "You're up to date!
  Romail 0.1.0 is currently the newest version available" (running
  0.2.0).
- End to end (`crates/romail-app/tests/e2e_canvas.rs`, a fake Roder that
  speaks the app-server protocol and calls the real MCP server): a briefing
  written from mock mail; the agent's archive, label, trash and draft reach
  the mock server through the outbox, appear in "Actions taken" and undo
  once each; a shell command runs in the page's workspace folder; an
  injection mail does not change what the agent may do; with the Canvas off
  nothing listens and no engine opens; serving the Canvas alone stores no
  MCP token.
- Sender pictures: from a local mock HTTP source to the screen, and after a
  restart from the cache with zero new requests (`tests/avatars.rs`);
  header pictures at resolver level.
- Reader: the golden corpus of 30 messages (`tests/reader.rs`).
- Updates: the menu, palette and Settings entries reach the updater and
  say why it is off outside the bundle (`tests/chrome.rs`).
- Seen live: `--demo` with the real Roder installed on this machine wrote
  the briefing within about two minutes (summary, stats, three embedded
  conversations, timeline, tasks, waiting-on, can-wait, the failed send,
  "Actions taken" with its reads; no mail changed); the Roder process ended
  with the app. A Developer ID signed bundle was built into a scratch
  folder (`codesign --verify --deep --strict` passes; not notarised, not
  published).

Measured during the round (release build, machine in normal use); the
final check's numbers follow below this table:

| What | Before this round (c7d3b36) | Now | Target |
| --- | --- | --- | --- |
| `--demo --demo-threads 300 --startup-trace=exit`, 7 runs, to the first frame | 139 - 170 ms (first run 683) | 144 - 186 ms (first run 557) | 300 ms |
| same, to the first page of rows (the demo's rows arrive by mock sync) | 615 - 651 ms | 615 - 664 ms | |
| List scrolling, demo with pictures, 15 - 20 s | median 3.5 - 4.3 ms, p99 7.7 - 8.1 | median 4.3 - 4.5 ms, p99 7.9 | 8.3 ms |
| Command palette opening and closing, 15 s | median 3.4 ms, p99 7.2 | median 3.3 ms, p99 7.1 - 7.3 (was p99 21 before the rows were virtualised) | 8.3 ms |
| Canvas with a 300-block briefing, moving through it, 15 s | | median 3.5 ms, p95 6.3, p99 7.8 | 8.3 ms |
| Contacts, a picture per row, 15 s | | median 3.0 ms, p99 6.6 | 8.3 ms |
| Idle CPU, `--offline`, 60 s | | 0.00 CPU-s | |
| Idle CPU, `--demo` (three accounts, one IMAP with IDLE, in-process mock servers polling every 5 s), 60 s | 0.71 CPU-s | 0.71 CPU-s (Canvas open or not) | |
| Memory (phys_footprint), default window | 116 MB (demo) | 117 MB demo inbox, 121 MB with the Canvas open, 91 MB `--offline` | 250 MB |

`ROMAIL_PERF_SCENARIO=palette|canvas|contacts` with `--perf-report <S>`
repeats the last rows; `ROMAIL_PERF_LABELS=<N>` adds N labels to the first
demo account.

At the final check (release build of the final tree; the machine was busy
with unrelated browser test jobs, load average 4 - 20, so these are upper
bounds; each comparison was run interleaved with the release build of
72b25da under the same load):

| What | Measured | Target |
| --- | --- | --- |
| `--offline` cold start on a copy of a demo-synced cache (45,005 conversations / 74,402 messages), to the first frame with rows, 7 runs | 215 - 293 ms at load 4 - 5 (72b25da: 238 - 259 ms interleaved); 258 - 362 ms at load 18 (72b25da: 286 - 380 ms) | 300 ms |
| `--demo --demo-threads 300`, to the first frame, 7 runs | 225 - 283 ms (72b25da interleaved: 227 - 258 ms) | 300 ms |
| Frame build, `--perf-report 15`: list / palette / Canvas / Contacts | p99 5.2 - 5.9 / 4.6 / 5.1 / 5.0 ms; 1 - 4 frames over 8.3 ms per 15 s | 8.3 ms |
| Same with 600 extra labels in the sidebar (1440 x 900, 3 runs) | median 2.3 ms, p99 7.2 - 7.3 ms, 3 - 8 frames over 8.3 ms (before the linear label tree: p99 7.4 - 8.8, 8 - 35 over) | 8.3 ms |
| Idle CPU, 60 s after 45 s | `--offline` on the 45k cache 0.00 CPU-s; `--demo` 0.75 CPU-s (in-process mock servers and the demo's 5 s polling) | ~0 |
| Memory (phys_footprint) at rest | 89 MB `--offline` (45k cache), 123 MB `--demo` | 250 MB |
| Store benchmarks (`cargo bench -p romail-store`, 100k messages) | inbox first page 0.17 ms, open database plus first page 0.90 ms, opening a conversation 9 - 23 µs, search first page 0.05 - 5.5 ms (common long prefix 23 ms), local archive 0.18 ms | |

Under that load the store benchmarks run about 1.5x slower than the
figures below from the previous round.

### Earlier rounds

State at the final check of this round (19 Dec 2026; Apple silicon, release
build, mock Gmail API server and mock IMAP/SMTP server; **no real Google
account was ever used**, so nothing here is a statement about real Gmail,
real IMAP servers or Google's real error texts):

- `cargo test --workspace --no-fail-fast`, run twice on the final tree:
  57 test binaries (doc tests included), 1,224 passed, 0 failed, 0 ignored, both
  times. `cargo clippy --workspace --all-targets` (also with
  `--all-features`) and `cargo fmt --all --check` are clean;
  `cargo build --workspace --release` builds without warnings.
- Every window test suite of `romail-app` now runs under a hard deadline
  (`tests/hang_guard`, 180 s, exit code 124 with the test's name), so a
  test that stops making progress fails instead of running for hours (T1).
  The cause found for the hung `thread_list` scrolling test was a
  load/evict feedback loop in the list's page cache; it is closed and a
  backstop stops any page from being reloaded by frames alone more than a
  few times (`a_page_that_keeps_vanishing_is_not_reloaded_for_ever`).
- End to end on the app's real service stack against the mock servers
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
  - on a plain (non-Gmail) IMAP server, deleting a label first moves the
    folder's mail to Archive, and a draft upload whose answer was lost
    leaves exactly one draft after the retry (also on Gmail);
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
- Seen live on this machine (demo data, release build or the signed bundle):
  - `dist/Romail.app` signed with the local Developer ID (hardened runtime,
    App Group, not notarised; `codesign --verify --deep --strict` passes,
    Gatekeeper says "Unnotarized Developer ID") launched in demo mode with
    three accounts, one of them over IMAP, and the MCP server listening;
  - the same bundle with an empty data directory opens on the first-run
    screen, and "Add your account" shows the e-mail + app password form
    with the 2-Step Verification / app-password steps; typing a Gmail
    address fills `imap.gmail.com:993` / `smtp.gmail.com:465` under
    Advanced, where "Sign in with Google (OAuth client required)" lives
    (`docs/screenshots/add-account*.png`). No real credentials were entered;
  - single-letter shortcuts keep working after clicks on the toolbar, the
    status bar and the reader (the focus fix of this round);
  - in earlier passes of this round: the notch popup drawn without taking
    keyboard focus, the clipboard emptied within a second of `kill -9`
    with a demo code on it, the MCP bridge from inside the signed bundle
    (initialize, tools/list, search, a send raising the in-app prompt;
    Deny and Send both answered and audited), `cmd-p` opening the system
    print sheet with a preview of the conversation, and the accessibility
    tree read and pressed through the macOS accessibility API.
- **Not seen live:** a system notification on screen (macOS asks for
  permission once; the prompt was not answered), the widget placed on a
  desktop, the system accent colour and Reduce Transparency / Increase
  Contrast changing while the app runs, fullscreen and Spaces, and a
  VoiceOver session by a person. `code-mail.png` and `notch-code.png` in
  `docs/screenshots` predate this round's theme (recapturing them puts a
  code on the clipboard). The round-4 screenshots (`canvas*.png`,
  `waiting.png`, `selection.png`, `reader-*.png`, `settings-*.png` and the
  refreshed inbox, palette, snooze, contacts, outbox, settings and
  small-window shots) were taken with `--demo` before the review fixes, so
  they do not show the Waiting sidebar entry or the Assistant close
  button.
- Roder was exercised live in an earlier round (summaries, questions,
  cancel, and two prompt-injection runs that ran no tool) with Roder 0.7.6;
  not repeated.

Measured at the final check, release build, machine in normal use (load
average 7 - 11 from unrelated jobs):

| What | Measured | Target |
| --- | --- | --- |
| Process start to the first display frame carrying inbox rows (`--offline --startup-trace=exit`, 36,200 conversations / 60,595 messages / 97 MB cache, 11 runs) | 191 - 276 ms, median 204; all 11 under 300 | 300 ms |
| Frame build time during the first sync and the download of older mail, three demo accounts (two Gmail API, one IMAP), mock servers in the same process | 2 runs of 30 s (about 3,650 frames): median 2.1 ms, p99 4.9 - 5.1, max 12.6 - 19.8, 5 frames over 8.3 ms, 0 - 2 over 16.7; one run of 110 s (13,339 frames): median 2.2, p99 5.2, max 13.8, 15 over 8.3, 0 over 16.7 | 8.3 ms |
| Search as you type, first 8 rows, on the 36,200-conversation cache (one or two letters, `the`, `for`, `you`; 7 runs each) | median 0.4 - 0.8 ms, max 1.7 ms. The "N results" count (up to 500) follows separately: 2 - 37 ms, cancelled when the next key arrives | 30 ms |
| Opening a large HTML mail (release test, test platform) | 1 MB: 41 ms to the first frame, +18 MB peak, +3 MB kept; 5 MB: 66 ms, +39 MB peak, +6 MB kept; 20 MB: 68 ms, +54 MB peak, +6 MB kept (the renderer converts the first 2 MB) | |
| Reading 1 MB of HTML with CoreText layout, stage by stage (`cargo test -p romail-app --release --test reader large_html -- --nocapture`): newsletter / 200-row data table / right-to-left / 50-message conversation | background (HTML to blocks + preparation): 45 / 16 / 30 / 33 ms; opening frame 7 / 5 / 19 (first Arabic font use) / 2 ms; paging and wheel frames median 0.8 - 1.9 ms, max 3.2 ms; at most 8 KB of text laid out per frame (the data table was one 45 KB element: 16 - 24 ms to open, 4 - 5 ms every frame it was on screen) | 8.3 ms a frame, 100 ms background |
| Idle CPU, `--offline`, 60 s | 0.00 CPU-s | |
| Idle CPU, `--demo` (in-process mock servers and IDLE), 60 s | 0.77 CPU-s | |
| Memory (phys_footprint), default window, `--offline` | 74 - 78 MB | 250 MB |

Where a cold start goes (a typical run): about 50 ms to GPUI's application
set-up, 15 ms to `applicationDidFinishLaunching`, under 2 ms for Romail's own
set-up, 37 ms creating the window, under 1 ms building the views with the
page read in the background meanwhile, then about 88 ms until the first
display-link frame puts it on screen. Earlier in this round, on a busier
machine, other runs took 245 - 669 ms; the spread is AppKit, GPUI window
creation and the window server, not Romail's work (about 20 - 30 ms).

Store micro-benchmarks (`cargo bench -p romail-store`, 100k messages):
inbox first page 0.16 ms, open database plus first page 0.54 ms, opening a
conversation 6 - 17 µs; search first page of 100: one or two letters
1.6 - 1.9 ms, typical word 1.2 ms, worst-case common word 2.0 ms, common
long prefix 17.6 ms; local archive 0.13 ms.

Measured earlier in this round, not repeated at the final check: memory
206 - 226 MB under sustained use at the default window size, and 256 - 261
MB with a window filling a 3024 x 1964 display (GPU surface memory, over
the 250 MB budget).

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
- By default HTML mail is shown as its sender designed it (Settings >
  Reading > "Show emails as designed (full HTML)"): laid out with litehtml
  (an HTML/CSS layout engine, built in; no browser engine) and drawn on a
  white page. Nothing in the message runs, no style sheet or font is
  fetched, links open in your browser on a click, and inline images come
  from the message. "Load remote images" (on by default) lets that view
  fetch the sender's images over HTTPS without cookies, which tells the
  sender when and where the mail was opened; turn it off to block them.
  Turning full HTML off, or the toolbar's Designed / Readable switch, shows the
  readable view instead: the HTML converted to styled text, which never
  loads remote content (inline images are listed as attachments).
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
- Printing (`cmd-p`) builds the page from the sanitised message text (no
  web view) and opens the system print panel; it was opened once in demo
  mode, nothing was printed.
- On a plain (non-Gmail) IMAP server a label is a folder. Deleting it moves
  its mail to the Archive folder first; snooze and mute move messages
  between folders, so a message's original folder is not remembered.
- On a plain SMTP server, if the answer to a send is lost after the server
  may already have accepted the message, Romail does not retry by itself:
  the Outbox marks it "may have been sent" and offers "Send again" (Gmail
  files the sent copy itself, which the retry finds).
- The Canvas needs Roder. Its shell commands start in the page's workspace
  folder and Roder runs sandboxed where it can, but that is best effort:
  a command can still `cd` elsewhere with the user's permissions, and if
  `sandbox-exec` cannot start, Roder runs without the sandbox. Apart from
  the rules above the sandbox allows by default, so a signed copy of
  Romail somewhere it does not know about (another folder, a disk image)
  can still be started; Keychain scoping keeps such a copy away from the
  user's secrets. The run token itself lives in Roder's memory; a shell
  that obtained it would still act only inside that run, recorded and
  undoable. The guardrails are kept deliberately simple (no confirmation
  steps).
- Keychain items belong to the data directory. A real (non-demo) Romail
  started with another `--data-dir` or `ROMAIL_DATA_DIR` does not see the
  sign-ins of the default directory and asks to sign in again there.
- BIMI logos found through DNS are shown for the sender's domain without
  checking the message's DMARC result (the message model does not keep
  `Authentication-Results` yet), so a spoofed message from a BIMI domain
  can carry that brand's logo.
- The Waiting entry has no count.
- With hundreds of labels the sidebar stays within the frame budget at
  p99 in the measurements above, but a sidebar rebuild during sync still
  costs a few milliseconds.
- Sender pictures from message headers are not fed yet: the app's message
  model does not keep raw headers, so pictures come from Contacts and the
  remote sources; the header path is tested in the resolver only. The
  Google profile photo is not used.
- The macOS build requires macOS 14 or later and was tested on Apple silicon.
  The Windows x64 preview was tested in demo mode. Notifications, the Dock
  badge, the widget, and the notch popup are macOS integrations.
