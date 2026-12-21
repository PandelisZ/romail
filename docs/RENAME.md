# Romail → RumoMail: what changed and what an existing user sees

Romail 0.2.x became RumoMail: new display name, binaries `rumomail` and
`rumomail-mcp`, bundle identifier `com.rumomail.app`, repository
`PandelisZ/rumomail`, site rumomail.com. This page records what was kept
on purpose, what each macOS mechanism tied to the old identity does now, and
what someone updating from 0.2.x goes through.

## Kept on purpose (stored-data identifiers)

| What | Value | Where in code |
|---|---|---|
| Data folder | `~/Library/Application Support/Romail` and every file in it (`romail.db`, `config.toml`, `ui-state.json`, `themes/`, `canvas/`, `widget-snapshot.json`, ...) | `config::LEGACY_DATA_FOLDER` |
| Old Keychain service | `sh.roder.romail` (read once per item, then copied) | `config::LEGACY_KEYCHAIN_SERVICE` |
| Windows credential prefix | `sh.roder.romail/...` | `rumomail-platform/src/credentials.rs` |
| Reserved server labels | `Romail/Snoozed`, `Romail/Muted` on users' Gmail / IMAP accounts | `labels::RESERVED_LABEL_ROOT` |
| Virtual All Mail id, waiting membership | `ROMAIL_ALL`, `\u{1f}romail:waiting` (in the database, ui-state, MCP results) | `model::system_labels::ALL_MAIL`, `rumomail-store/src/write.rs` |
| Sparkle EdDSA key | login Keychain account `sh.roder.romail` | `scripts/appcast/sparkle.sh` `SPARKLE_KEY_ACCOUNT` |
| Notary profile | `romail-notary` (local machine state) | `scripts/release.sh` |
| Old feed | `raw.githubusercontent.com/PandelisZ/romail/main/appcast.xml` (what 0.2.x polls; GitHub redirects it after the repository rename) | `appcast.xml` at the repository root |

Still accepted from 0.2.x: `ROMAIL_*` environment variables (each
`RUMOMAIL_*` falls back to its old name, `config::env`), `romail://` links
(registered in `CFBundleURLTypes` next to `rumomail://`, parsed alike,
`deeplink::LEGACY_URL_SCHEME`), MCP tokens starting `romail_mcp_`
(`token::LEGACY_TOKEN_PREFIX`), and `romail::Action` ids in `[keymap]`
(`keys::current_action_id`).

## 1. Data folder

Unchanged. RumoMail opens the same database, config, UI state, themes and
canvases. Nothing is copied or moved.

## 2. Keychain

Romail stored secrets as **file-based generic-password items in the login
Keychain** (no data-protection keychain, no access group): service
`sh.roder.romail`, account =

- `<lower-case e-mail>`: OAuth tokens (JSON) of Gmail API and IMAP-XOAUTH2
  accounts;
- `imap-password:<lower-case e-mail>`: IMAP/SMTP app passwords;
- `mcp-bearer-token`: the MCP server's token (only once MCP was enabled).

Each item's access list trusts Romail's designated requirement, which names
the identifier `sh.roder.romail`. RumoMail's requirement names
`com.rumomail.app`, so macOS asks before RumoMail may read an old item:

> RumoMail wants to use your confidential information stored in
> "sh.roder.romail" in your keychain. To allow this, enter the "login"
> keychain password. [Always Allow] [Deny] [Allow]

What RumoMail does about it (`rumomail_core::keychain::LayeredKeychain`):

- RumoMail keeps its secrets under its own service, `com.rumomail.app`.
  A secret that is only under `sh.roder.romail` is read once and **copied**
  to `com.rumomail.app`. RumoMail created the copy, so macOS never asks
  about it. "Allow" and "Always Allow" are therefore equally final.
- All secrets are read **in one batch at launch**, one after another,
  before the sync workers start (`Backend::read_secrets_once`): the
  questions come together right after the first launch, not mid-sync.
- **Deny** (or Cancel) is remembered until RumoMail quits: the account shows
  the usual "enter the password again" / "sign in again" state (the error is
  `AuthRequired`), and no further dialogs appear for it. Entering the
  password or signing in again writes only `com.rumomail.app`, which never
  asks. Relaunching asks once more.
- A denied MCP token stops the MCP server with that message in
  Settings > Agents (MCP); the token is **not** replaced (that would
  disconnect every agent). Relaunch and allow, or regenerate it there.
- The old items stay (Romail 0.2.x still finds them if someone goes back).
  Removing an account deletes both.

Not done: signing RumoMail with the code-signing identifier
`sh.roder.romail` (while its bundle identifier is `com.rumomail.app`) would
keep the old designated requirement and avoid every Keychain question, at
the cost of a signature identifier that no longer matches the bundle. Left
as a decision.

## 3. Things macOS keeps per bundle identifier

- **NSUserDefaults.** Romail itself stored nothing there; Sparkle did
  (`SULastCheckTime`, `SUSkippedVersion`, `SUHasLaunchedBefore`,
  `SUUpdateGroupIdentifier`, ...) and AppKit did (panel folders). On the
  first launch, before Sparkle starts, every key of the `sh.roder.romail`
  domain is copied into `com.rumomail.app` that is not already there, and
  `RumoMailMigratedFromRomail` is set so it never runs again
  (`migrate::migrate_preferences`). The old domain is left alone. Romail's
  own settings are in `config.toml` and need nothing.
- **Notifications.** A new identifier starts "not determined". RumoMail asks
  as before, once the backend has started, notifications are on and there
  is an account (`Pipeline::request_notification_permission`): one system
  prompt. The old "Romail" entry stays in System Settings > Notifications
  until macOS forgets it.
- **Open at login** (`SMAppService.mainApp`): registered per identifier.
  RumoMail cannot see Romail's registration, so it shows as off; the user
  turns it on again in Settings > General.
- **Default mail app.** Launch Services keeps `mailto:` as
  `sh.roder.romail`. When it still says so and no app with that identifier
  is installed, RumoMail asks to become the handler again
  (`migrate::restore_default_mail_app`); macOS may confirm.
- **URL schemes.** `rumomail` and `romail` are both registered.
- **Widget.** The extension is now `com.rumomail.app.widget` and a
  team-signed build shares the App Group `<TEAMID>.com.rumomail.app`. The
  snapshot in it is rewritten by the app after the first sync, so nothing
  is migrated. Widgets the user had placed belonged to the old extension and
  disappear; they are added again from the widget gallery. The old group
  container is left behind (a few kilobytes).
- **Services, login helpers, XPC:** none exist.
- **Contacts access** (sender pictures) is asked again the first time a
  picture is looked up.

## 4. MCP

Romail never wrote client configurations; Settings > Agents (MCP) shows
snippets the user pastes. They name the server `romail` (the user's own
label in their client) and either

- **HTTP**: `http://127.0.0.1:47800/mcp` with `Authorization: Bearer
  romail_mcp_...`. Port and token are unchanged, so these clients keep
  working with no change (after the one Keychain question for the token).
- **stdio bridge**: command
  `/Applications/Romail.app/Contents/MacOS/romail-mcp` with
  `ROMAIL_MCP_URL` / `ROMAIL_MCP_TOKEN` in its environment. That path
  disappears. Once per bridge location, RumoMail looks at
  `~/.claude.json`, `~/Library/Application Support/Claude/claude_desktop_config.json`,
  `~/.codex/config.toml`, `~/.roder/config.toml` and `~/.cursor/mcp.json`
  and replaces exactly that quoted path (also for a `Romail.app` in
  `~/Applications` or next to the running bundle) by the current bridge
  (`/Applications/RumoMail.app/Contents/MacOS/rumomail-mcp`), only when
  the old path no longer exists and the file parses before and after;
  nothing else in the file changes and the permissions are kept
  (`migrate::rewrite_agent_configs`). The new bridge reads the old
  `ROMAIL_MCP_*` variables, and the token is unchanged.

What an already-connected agent experiences: HTTP clients notice nothing.
stdio clients configured in one of those files pick up the new path the next
time they start the server (a running session keeps its old bridge process
until restarted). A stdio client configured anywhere else (a project's
`.mcp.json`, another editor) fails to start the server until its command is
changed to the new path. Tool names are unchanged; the server reports its
name as `rumomail`, which clients do not use for routing.

## 5. Updating through Sparkle

Sparkle 2.11 looks inside the downloaded archive for, in order,
`{installed bundle's file name}`, `{CFBundleName}.app`, or a bundle with the
installed app's identifier (Autoupdate: "Searched %@ for {%@}.(app%@) or
bundle identifier %@"). The rename changes all three, so an archive holding
`RumoMail.app` is not found by any 0.2.x install. Therefore
`scripts/release.sh` puts the new app into the Sparkle zip **as
`Romail.app`** (the DMG holds `RumoMail.app`):

- 0.2.x finds it by name; RumoMail (installed as `RumoMail.app`) finds later
  updates by bundle identifier.
- Sparkle installs in place of the running bundle, so a 0.2.x install
  becomes RumoMail at `/Applications/Romail.app` and relaunches it.
- The code-signing check passes: the new app satisfies the "Developer ID
  requirement with team identifier" of the old one (same team), although
  the identifier differs.
- On that first launch RumoMail renames itself to `RumoMail.app` in the same
  folder when the name is free and the folder writable, and relaunches from
  there (`migrate::rename_running_bundle`). Otherwise it stays as
  `Romail.app` and works as usual (rename it in Finder at will).

`scripts/appcast/verify-rename-update.sh --old-harness <binary>` checks all
of this with the updater harness: an old-style bundle (`Romail.app`,
`sh.roder.romail.updaterharness`, the harness built from the Romail 0.2
tree) updating to the new one (`com.rumomail.app.updaterharness`), signed
the way `scripts/bundle.sh` signs. Scenarios: an archive with
`RumoMail.app` inside is rejected (nothing installed); the shipped layout
installs, relaunches, renames and relaunches again; RumoMail → RumoMail
finds the next update by identifier and keeps `RumoMail.app`; a taken
`RumoMail.app` leaves the app at `Romail.app`.

## 6. Update feed

Installed 0.2.x copies poll
`https://raw.githubusercontent.com/PandelisZ/romail/main/appcast.xml`,
which GitHub redirects once the repository is renamed, so `appcast.xml`
stays at the repository root and `scripts/release.sh` keeps writing it. New
builds' `SUFeedURL` is
`https://raw.githubusercontent.com/PandelisZ/rumomail/main/appcast.xml`
(`SPARKLE_DEFAULT_FEED`), not rumomail.com yet.

## Step by step, for someone on Romail 0.2.x

1. Romail offers the update (Sparkle's window, or "Install on Quit").
2. It installs and relaunches; RumoMail starts from `Romail.app`, renames
   the bundle to `RumoMail.app` and starts again (a second launch a moment
   later). A Dock icon kept in the Dock is stored as a file reference and
   should follow the rename (not verified here); if it shows a question
   mark, drag RumoMail.app to the Dock again.
3. One Keychain question per stored secret (see section 2), right after the
   window appears. Answering "Allow" is enough; each is asked once.
4. The notification permission prompt.
5. Mail, settings, themes, canvases, shortcuts and the update schedule are
   as they were. MCP clients over HTTP, and stdio clients in the files
   listed above, keep working.
6. To redo by hand: add the widget again, turn "Open at login" on again,
   and check the default mail app if macOS asked and was told no.
