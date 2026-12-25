# RumoMail guide

[Back to RumoMail](../README.md) · [Gmail setup](#use-it-with-gmail) · [Keyboard shortcuts](#keys) · [Limitations](#limitations)

## Use it with Gmail

### With an app password (the default)

1. Turn on 2-Step Verification for the Google account, then create an app
   password at <https://myaccount.google.com/apppasswords>.
2. In RumoMail: add an account, enter the address and the 16-letter app
   password (spaces are fine).

RumoMail tests the connection before it saves anything and names what is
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

RumoMail ships no Google credentials. You create an OAuth client in your own
Google Cloud project and give RumoMail its id and secret:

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
5. Give them to RumoMail in one of three ways:
   - in the app: Settings (`cmd-,`) → Accounts, or *Advanced* in the add-account form;
   - in `~/Library/Application Support/Romail/config.toml`:

     ```toml
     [google]
     client_id = "1234-abc.apps.googleusercontent.com"
     client_secret = "GOCSPX-..."
     ```
   - in the environment: `RUMOMAIL_GOOGLE_CLIENT_ID`,
     `RUMOMAIL_GOOGLE_CLIENT_SECRET`.
6. Add an account. Your browser opens Google's consent page; RumoMail listens
   on `127.0.0.1` for the answer (PKCE, loopback redirect). Refresh tokens go
   to the macOS Keychain, never to a file or the log.

## AI with Roder

The first-run screen, and later *Choose your AI…* in the command palette, in
Settings › Assistant or in the assistant panel (`cmd-j`), connects one of:

- **ChatGPT**, with your plan. If Codex is signed in on this computer that is
  all it takes; otherwise you sign in through your browser.
- **Claude**, through the Claude Code on this computer. RumoMail finds it and
  its sign-in, and offers to sign in if there is none.
- **Google Gemini**, **OpenAI**, **Anthropic**, **OpenRouter** or **xAI**, with
  an API key. It is kept in the Keychain and handed only to the request that
  needs it. The provider bills what you use.

RumoMail says hello once to see that it answers, then uses it for the
assistant and for sorting channels. The Canvas runs an agent that is never
given an API key: with one, it keeps using ChatGPT if you are signed in there.

RumoMail.app comes with a [Roder](https://roder.sh) of its own (Apple silicon).
A Roder you already use shares its sign-in and settings in `~/.roder`. A build without one looks at
`~/.local/bin/roder`, then on `$PATH`; set `[ai] roder_path` (or
`RUMOMAIL_RODER_PATH`) to run another Roder, and `[ai] model`
(or `RUMOMAIL_AI_MODEL`) to pick a model. `cmd-j` opens the panel; without
Roder it explains what is missing.

`cmd-shift-s` summarizes the open conversation: where it stands and what is
left for you to do, in a sentence or two and never more than 280 characters.
With ChatGPT or an OpenAI key it asks GPT-6.1 Terra, with Claude or an
Anthropic key Claude Sonnet 5.6, because they are quick. If your account does
not have that model, or you use another provider, your own model writes it.

Mail is untrusted input. RumoMail runs `roder exec` in an empty temporary
directory with approvals denied and no bypass mode, and passes mail text
inside delimiters that mark it as data. One-time codes are redacted before
any text reaches Roder.

## Channels

Channels sort your Inbox into rooms in the sidebar: `#general`,
`#newsletters`, `#receipts`, `#notifications` and any you make. Choose
**Set up channels** in the sidebar to turn them on, for new mail only or for
the mail already in your Inbox too. Right-click a channel and choose
**Sort Mail Again…** to choose again; what you moved yourself stays put.

- **Make one** with **New channel…**, or press `shift-c` on a conversation
  and type a name nothing has yet.
- **Teach it** by moving conversations in with `shift-c`. Similar mail
  follows as it arrives, and what you moved yourself stays put. `z` undoes.
- Click the channel you are in once more to go to All Mail. The cog beside
  **Channels** has its settings; a click on a section's name folds it.
- It learns from you. After you move mail, RumoMail works out what you mean by
  each channel before it sorts the next mail, and looks up where you
  put earlier mail from the same sender. **Edit Channel…** shows what it learned.
- Channels live on this Mac. They add no Gmail labels, and archiving a
  conversation takes it out of its channel.

Sorting uses your own AI account and a quick model of the AI you chose:
Claude Haiku 5.5 with Claude, `gpt-6-luna` with ChatGPT, Gemini Decision 2 with
an OpenRouter key (only where nothing of the mail is kept). It sends the
sender, subject and text of the Inbox mail it sorts to the model provider: at
most 20,000 tokens of a message, without quoted replies, pictures, attachments
or full link addresses. Mail RumoMail recognises as carrying a one-time code
is not sent. Right-click a channel to turn them all off.

## The Canvas

The Canvas is the first row of the sidebar (`g b`). Each morning (Settings >
Assistant, 07:30 by default) an agent running in Roder reads the new mail
and writes today's briefing: what needs you, conversations embedded with
Reply and Open, a timeline, tasks, what you are waiting on, what can wait.
Earlier days stay in the day strip. `Refresh` rewrites today's page; the
"Ask Canvas" field and new pages (`+`) let you ask for anything: tidy the
newsletters, draft replies, look something up with a shell command.

There are no approval prompts. The agent works inside these guardrails,
enforced in code ([Canvas guide](CANVAS.md)):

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
RumoMail's data directory, run or copy RumoMail's own app (the running bundle,
`/Applications/RumoMail.app`, `~/Applications/RumoMail.app`), start apps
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
and for the `rumomail-mcp` stdio bridge inside the app bundle.

## Notifications, codes, widget

- **Notifications** arrive for new mail that reached the inbox while RumoMail
  was running (never for the first download), with Archive, Mark as Read and
  Reply actions. Per-account and per-label rules, quiet hours and a per-sync
  limit are in Settings → Notifications. macOS asks for permission when the
  first account is added.
- **One-time codes** in new mail are copied to the clipboard (marked as
  concealed, so clipboard managers skip them, and cleared after a while if
  the clipboard still holds the code; a small helper process clears it even
  if RumoMail crashes or is killed first), shown in a popup under the notch (or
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
  `/Applications` (or `scripts/bundle.sh --register`), "RumoMail" appears in
  the widget gallery in small, medium and large sizes.

## Keys

`?` lists every shortcut in the app and `cmd-k` opens the command palette,
which also shows them. The essentials:

| Keys | Action |
| --- | --- |
| `j` / `k`, `enter` or `o`, `u` | Next / previous, open, back to the list. Opening marks as read, and so does a click; `j` and `k` do not |
| `e`, `#`, `s`, `shift-u` | Archive, trash, star, mark unread |
| `l`, `v` | Label as…, move to… |
| `shift-c` | Move to a channel… |
| `x` | Select (then act on all selected) |
| `z` | Undo the last action (archive, trash, label, send within the undo window) |
| `c`, `r`, `a`, `f` | Compose, reply, reply all, forward |
| `shift-r` | Reply inline, under the conversation |
| `h`, `m` | Snooze, mute |
| `shift-b` | Block the sender (their Inbox mail goes to Trash; `z` undoes it) |
| `cmd-shift-enter` | Send later |
| `g o`, `g c` | Outbox, contacts |
| `g b` | The Canvas (today's briefing); `[` / `]` previous / next day, `i` ask here |
| `cmd-ctrl-s` | Show / hide the sidebar |
| `cmd-shift-p` | Print the conversation |
| `cmd-enter`, `escape` | Send, close |
| `/`, `cmd-k` | Search, command palette |
| `cmd-p` | Quick prompt: search mail or ask the assistant |
| `g i`, `g s`, `g d`, `g l` | Go to Inbox, Starred, Drafts, a label |
| `cmd-1` (or `cmd-0`) | All accounts |
| `cmd-2` … `cmd-9` | Switch to account 1 … 8, in sidebar order |
| hold `cmd` | Show the shortcuts of what is on screen (⌘ ones, and the letters of icon buttons) |
| `tab` | Move between sidebar, list and reader |
| `left` / `right` | Collapse / expand a nested label in the sidebar |
| `cmd-j` | AI panel |
| `cmd-shift-v` | Copy the last one-time code |
| `cmd-,` | Settings |

## Try it without a Google account: demo mode

```sh
cargo run --release -p rumomail-app -- --demo
# or
open dist/RumoMail.app --args --demo
# from the welcome screen on; "Add your account" brings the sample accounts
open dist/RumoMail.app --args --demo-first-run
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
says "Demo briefing" at the top (`RUMOMAIL_DEMO_CANVAS=scripted` or `agent`
chooses). Nothing leaves the machine apart from Roder's calls to its model.
Its data lives in a `demo` folder inside the data directory and is rebuilt on
every start, separately from your real cache.

| Option | Effect |
| --- | --- |
| `--demo-threads <N>` (or `RUMOMAIL_DEMO_THREADS`) | Conversations per account, default 300 |
| `--demo-code-after <S>` | Deliver a sign-in code mail after S seconds, to see the code popup |
| `--mcp` | Turn the MCP server on for this run |
| `--data-dir <DIR>` | Keep the database and settings somewhere else |
| `--dark`, `--light`, `--window-size 1440x900` | Appearance |
| `--keys "j j enter"` | Type keystrokes after start-up |
| `--offline` | Show the cache only: no sync, no MCP server |
| `--startup-trace` (`=exit` to quit afterwards) | Print the time of every start-up stage up to the first painted page |
| `--perf-report <S>` | Move through the list for S seconds from the moment the window opens, print the frame build times, quit |

## Limitations

- **Gmail compatibility.** Automated tests cover sign-in, syncing, sending
  and search with local test servers. We haven’t verified those steps with
  a live Gmail account for 0.2.1. You can [explore with sample mail](#try-it-without-a-google-account-demo-mode)
  before connecting your account.
- Local builds use ad-hoc signing by default. This differs from the signed
  and notarized 0.2.1 download.
- By default HTML mail is shown as its sender designed it (Settings >
  Reading > "Show emails as designed (full HTML)"): laid out with litehtml
  (an HTML/CSS layout engine, built in; no browser engine) and drawn on a
  white page. In dark mode, "Darken emails in dark mode" (on by default)
  repaints light mail in dark colours, keeping brand colours and readable
  contrast; images are never inverted and mail that is already dark is
  left alone. The toolbar's sun/moon button (or Shift-D) shows a sender's
  original colours and remembers that per sender; printing always uses the
  original colours. Nothing in the message runs, no style sheet or font is
  fetched, links open in your browser on a click, and inline images come
  from the message. "Load remote images" (on by default) lets that view
  fetch the sender's images over HTTPS without cookies, which tells the
  sender when and where the mail was opened; turn it off to block them.
  To make moving through your mail instant, RumoMail gets the next few
  conversations ready while you read; for those it fetches only images
  the mail gives a real size (never tracking pixels), and none at all when
  "Load remote images" is off. Getting a conversation ready does not mark
  it read.
  Turning full HTML off, or the toolbar's Designed / Readable switch, shows the
  readable view instead: the HTML converted to styled text, which never
  loads remote content (inline images are listed as attachments).
  A mail whose layout would take too long (deeply nested tables) is shown
  as text with a note instead, and remembered; "Show designed anyway" on
  the note, or the Designed switch, tries it again.
- Gmail API accounts have no push: new mail is found by polling Gmail's
  history, quickly while you use the app and rarely when it sits idle or
  the Mac runs on battery. IMAP accounts get new mail through IDLE.
- The first sync downloads the newest conversations and the app is usable
  at once; older mail follows in the background (a year by default, per
  account in Settings, with pause and "everything"). Mail older than the
  chosen range is found through search, which also asks the server.
- Snooze and send later are kept by RumoMail: a snoozed conversation carries
  a `Romail/Snoozed` label on the server and comes back when RumoMail runs at
  or after its time; a scheduled message leaves when RumoMail runs at or
  after its time. With RumoMail closed, neither happens.
- The MIME code is not one module: reading differs by source (the Gmail
  API returns a parsed JSON tree, IMAP returns BODYSTRUCTURE and raw
  parts), so each backend has its own reader on the same parser
  (`mail-parser`) and the same header rules in `rumomail-core`. Building
  outgoing mail and sanitising and rendering HTML exist once
  (`rumomail-gmail`) and serve both.
- Accessibility: the window has a macOS accessibility tree (VoiceOver,
  Accessibility Inspector, Voice Control). Readable and operable: the
  sidebar, the conversation list (each row says unread/starred state,
  people, subject, snippet, date and labels), the reader (subject, one
  heading per message, the text, links, attachments), the composer's
  fields and buttons, search, the command palette, pickers, settings,
  the shortcuts list, adding an account and the first-run screens. New
  mail and every notice in the window are spoken; when a one-time code is
  copied, RumoMail says that a code was copied, never the code. Limits: no
  context menus through accessibility (use the palette, `cmd-k`); a link
  in a message is offered as a link for its whole paragraph; formatting
  inside the message editor is not described; the notch popup is not in
  the tree. This was checked by reading the tree and pressing elements
  through the accessibility API, not yet in a full VoiceOver session by a
  person.
- Drafts made in another Gmail client can be edited and sent (`Edit draft`
  in the conversation, or `enter` in Drafts); their formatting is reduced to
  plain text when they are saved from RumoMail.
- The window can be as small as 560 x 400. Below about 1000 points wide it
  shows fewer panes (the one with keyboard focus and what fits beside it);
  `tab` / `shift-tab`, `enter` and `escape` move between them.
- Rich text is bold, italic, underline, strikethrough, links, lists, quotes
  and code; no inline images, fonts or colours.
- The widget refreshes when RumoMail writes a new snapshot; with RumoMail closed
  it shows the last state.
- A change that the server keeps refusing is given up after 15 minutes and
  8 attempts, undone locally and listed in the Outbox with Retry and
  Discard. Being offline or rate-limited never gives up.
- Protection against sending a message twice after a lost answer relies on
  Gmail keeping the Message-ID RumoMail sets and finding it by
  `rfc822msgid:` search; this was only checked against the mock server.
- Mail nested more than 256 HTML elements deep is shown as plain text.
- One-click unsubscribe is sent only to `https` targets, without cookies,
  and only after you confirm; it was exercised against the mock endpoint
  only.
- Printing (`cmd-shift-p`) builds the page from the sanitised message text (no
  web view) and opens the system print panel; it was opened once in demo
  mode, nothing was printed.
- On a plain (non-Gmail) IMAP server a label is a folder. Deleting it moves
  its mail to the Archive folder first; snooze and mute move messages
  between folders, so a message's original folder is not remembered.
- On a plain SMTP server, if the answer to a send is lost after the server
  may already have accepted the message, RumoMail does not retry by itself:
  the Outbox marks it "may have been sent" and offers "Send again" (Gmail
  files the sent copy itself, which the retry finds).
- The Canvas needs Roder. Its shell commands start in the page's workspace
  folder and Roder runs sandboxed where it can, but that is best effort:
  a command can still `cd` elsewhere with the user's permissions, and if
  `sandbox-exec` cannot start, Roder runs without the sandbox. Apart from
  the rules above the sandbox allows by default, so a signed copy of
  RumoMail somewhere it does not know about (another folder, a disk image)
  can still be started; Keychain scoping keeps such a copy away from the
  user's secrets. The run token itself lives in Roder's memory; a shell
  that obtained it would still act only inside that run, recorded and
  undoable. The guardrails are kept deliberately simple (no confirmation
  steps).
- Keychain items belong to the data directory. A real (non-demo) RumoMail
  started with another `--data-dir` or `RUMOMAIL_DATA_DIR` does not see the
  sign-ins of the default directory and asks to sign in again there.
- BIMI logos found through DNS are shown for the sender's domain without
  checking the message's DMARC result (the message model does not keep
  `Authentication-Results` yet), so a spoofed message from a BIMI domain
  can carry that brand's logo.
- The Waiting entry has no count.
- With hundreds of labels the sidebar stays within the frame budget at
  p99 in the [performance measurements](VERIFICATION.md), but a sidebar rebuild during sync still
  costs a few milliseconds.
- Sender pictures from message headers are not fed yet: the app's message
  model does not keep raw headers, so pictures come from Contacts and the
  remote sources; the header path is tested in the resolver only. The
  Google profile photo is not used.
- The macOS build requires macOS 13 or later and was tested on Apple silicon.
  The Windows x64 preview was tested in demo mode. Notifications, the Dock
  badge, the widget, and the notch popup are macOS integrations.
