# Test results and performance measurements

[Back to RumoMail](../README.md) · [Build instructions](BUILD.md) · [Current limitations](GUIDE.md#limitations)

These notes record individual development runs. Timings, signing status and
test coverage describe the builds tested at the time of each run.
See [Releases](https://github.com/PandelisZ/rumomail/releases) for published builds.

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
  RumoMail's own code, LaunchServices, `launchctl`, Apple events and the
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
  Developer ID signed `RumoMail.app` 0.2.0 (build 24) with Sparkle, zip, DMG,
  EdDSA signature (throwaway key), release notes and appcast in
  `dist/release/0.2.0/`. A scratch copy launched in `--demo` ("Check for
  Updates…" says updates are off in the demo). A copy re-signed under a
  scratch bundle identifier, started without `--demo` on an empty scratch
  data directory, asked the live feed and answered "You're up to date!
  RumoMail 0.1.0 is currently the newest version available" (running
  0.2.0).
- End to end (`crates/rumomail-app/tests/e2e_canvas.rs`, a fake Roder that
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

`RUMOMAIL_PERF_SCENARIO=palette|canvas|contacts` with `--perf-report <S>`
repeats the last rows; `RUMOMAIL_PERF_LABELS=<N>` adds N labels to the first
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
| Store benchmarks (`cargo bench -p rumomail-store`, 100k messages) | inbox first page 0.17 ms, open database plus first page 0.90 ms, opening a conversation 9 - 23 µs, search first page 0.05 - 5.5 ms (common long prefix 23 ms), local archive 0.18 ms | |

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
- Every window test suite of `rumomail-app` now runs under a hard deadline
  (`tests/hang_guard`, 180 s, exit code 124 with the test's name), so a
  test that stops making progress fails instead of running for hours (T1).
  The cause found for the hung `thread_list` scrolling test was a
  load/evict feedback loop in the list's page cache; it is closed and a
  backstop stops any page from being reloaded by frames alone more than a
  few times (`a_page_that_keeps_vanishing_is_not_reloaded_for_ever`).
- End to end on the app's real service stack against the mock servers
  (`crates/rumomail-app/tests/e2e_*.rs`):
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
  - an MCP client speaking stdio to the `rumomail-mcp` bridge binary, which
    reaches the running app's services: tools listed, a conversation read
    with its code withheld, snooze applied and synced, a send declined in
    the app.
- Seen live on this machine (demo data, release build or the signed bundle):
  - `dist/RumoMail.app` signed with the local Developer ID (hardened runtime,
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
| Reading 1 MB of HTML with CoreText layout, stage by stage (`cargo test -p rumomail-app --release --test reader large_html -- --nocapture`): newsletter / 200-row data table / right-to-left / 50-message conversation | background (HTML to blocks + preparation): 45 / 16 / 30 / 33 ms; opening frame 7 / 5 / 19 (first Arabic font use) / 2 ms; paging and wheel frames median 0.8 - 1.9 ms, max 3.2 ms; at most 8 KB of text laid out per frame (the data table was one 45 KB element: 16 - 24 ms to open, 4 - 5 ms every frame it was on screen) | 8.3 ms a frame, 100 ms background |
| Idle CPU, `--offline`, 60 s | 0.00 CPU-s | |
| Idle CPU, `--demo` (in-process mock servers and IDLE), 60 s | 0.77 CPU-s | |
| Memory (phys_footprint), default window, `--offline` | 74 - 78 MB | 250 MB |

Where a cold start goes (a typical run): about 50 ms to GPUI's application
set-up, 15 ms to `applicationDidFinishLaunching`, under 2 ms for RumoMail's own
set-up, 37 ms creating the window, under 1 ms building the views with the
page read in the background meanwhile, then about 88 ms until the first
display-link frame puts it on screen. Earlier in this round, on a busier
machine, other runs took 245 - 669 ms; the spread is AppKit, GPUI window
creation and the window server, not RumoMail's work (about 20 - 30 ms).

Store micro-benchmarks (`cargo bench -p rumomail-store`, 100k messages):
inbox first page 0.16 ms, open database plus first page 0.54 ms, opening a
conversation 6 - 17 µs; search first page of 100: one or two letters
1.6 - 1.9 ms, typical word 1.2 ms, worst-case common word 2.0 ms, common
long prefix 17.6 ms; local archive 0.13 ms.

Measured earlier in this round, not repeated at the final check: memory
206 - 226 MB under sustained use at the default window size, and 256 - 261
MB with a window filling a 3024 x 1964 display (GPU surface memory, over
the 250 MB budget).
