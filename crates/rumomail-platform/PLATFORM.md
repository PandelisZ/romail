# rumomail-platform: macOS integration notes

What this crate needs from the app bundle, what was found by experiment on
signing and entitlements, and how to wire the pieces into the app.

Tested on macOS 27.2.1 (26B131), Xcode 27.3, Apple silicon MacBook Pro with a
notched built-in display. Round 2 findings are from 2026-12-18 (ad-hoc
signatures only); round 3 findings are from 2026-12-19 and used the
Developer ID identity in the login keychain (team `7UNZ734ZYN`) for local
builds. Every "verified" below means it was run on that machine; everything
else is marked as not verified. Nothing was notarised or distributed.

## 1. What is in here

| Piece | Where | Needs a bundle? |
| --- | --- | --- |
| One-time-code extractor | `src/otp/` (`Extractor`, `redact`) | no |
| Notch popup (AppKit panel) | `src/notch/` (`NotchPanel`, `panel_facts`) | no |
| Concealed clipboard + auto-clear | `src/clipboard.rs` (`Pasteboard`, `auto_clear`) | no |
| Clipboard watchdog (R3) | `src/watchdog.rs`, binary `rumomail-clipboard-watchdog` | no (helper sits next to the executable) |
| Termination signals (R3) | `src/signals.rs` (`install`, `Termination`) | no |
| Wake / network / focus observers (R3) | `src/activity.rs` (`ActivityObserver`) | no |
| System appearance (R3) | `src/appearance.rs` (`SystemAppearanceSource`) | no |
| Print / save as PDF (R3) | `src/print.rs` (`AppKitPrinter`, `layout`) | no |
| Keychain secret store | `src/keychain.rs` (`KeychainSecretStore`) | no |
| Notifications, Dock badge | `src/notifications/` (`UserNotifier`) | yes, signed |
| Widget snapshot + reload | `src/widget.rs` (`SnapshotWriter`, `build_snapshot`) | reload: yes |
| `rumomail://` URLs | `src/urls.rs` (`dispatch`, `parse_urls`) | scheme registration: yes |
| Test doubles | `src/fake.rs` (now also `FakePrinter`, `FakeAppearance`, watchdog recording in `FakeClipboard`) | no |
| WidgetKit extension | `apple/RumoMailWidget/` (`build.sh appex`) | is one |
| WidgetCenter bridge | `apple/RumoMailWidgetBridge/` (`build.sh bridge`) | lives in one |

## 2. Findings

### Developer ID signed bundle (R3)

Verified with `scripts/bundle.sh --team-id 7UNZ734ZYN --sign "Developer ID
Application: … (7UNZ734ZYN)"`:

- `codesign` signs from the login keychain without a prompt on this machine.
  The app, `rumomail-mcp`, `rumomail-clipboard-watchdog`, the widget extension
  and the bridge library are all signed with the **hardened runtime**
  (`flags=0x10000(runtime)`) and a secure timestamp; `codesign --verify
  --strict` passes for the bundle and each helper.
- **No hardened-runtime exception is needed.** The app launches and runs
  (window opens, database migrates, the notification centre accepts its
  categories) with only this entitlement on the app:
  `com.apple.security.application-groups = [7UNZ734ZYN.com.rumomail.app]`.
  The helpers carry no entitlements. The app is not sandboxed.
- **The App Group entitlement works without a provisioning profile** for a
  Developer ID signature when the group id starts with the team id. Round 2
  had left this open.
- `spctl -a` reports `rejected, source=Unnotarized Developer ID`. That is
  expected and only matters on other Macs (Gatekeeper); it does not stop a
  locally built app from launching. Notarisation was not attempted.
- A signed copy launched from a second location registers its widget next
  to an existing copy with the same bundle id, and `chronod` switches to the
  newer one. After testing a build outside its final place, unregister it:
  `pluginkit -r <app>/Contents/PlugIns/RumoMailWidget.appex; lsregister -u <app>`.

### Notifications (UNUserNotificationCenter)

- Outside an app bundle `UNUserNotificationCenter.current()` raises an
  Objective-C exception, so `UserNotifier` never touches it there and reports
  `NotificationAuthorization::Unavailable`. Verified under `cargo run`.
- An ad-hoc signature is enough for the centre to accept the app: the
  delegate and both categories register with `usernoted`
  (`setNotificationCategories: 2`), and the permission prompt appears.
- **R3, Developer ID signed `RumoMail.app` (`com.rumomail.app`):** on first
  launch the system presented the permission prompt (`usernoted`:
  `Presenting <NotificationRecord app:"com.apple.notificationcenter.askpermissions"
  … req:"com.rumomail.app" … category:"permission"> as alert`). So the
  signed bundle is accepted and its status was "not determined" before.
  Nobody was there to answer; the prompt was withdrawn when the app quit.
  On the next launch no prompt was presented again, i.e. the system now
  holds a decision for the bundle id, and an unanswered prompt counts as
  "not allowed". The same happened to the demo bundle in round 2: its
  status reads `Denied` and `post_*` fails with "notifications are turned
  off for RumoMail in System Settings", also when the demo is re-signed with
  the Developer ID. **The decision is tied to the bundle id, not to the
  signature**: re-signing does not reset it.
- **Still not verified: a banner on screen, delivery into Notification
  Center, and the action buttons** (Archive, Mark as Read, Reply). They need
  a person to allow notifications: System Settings > Notifications > RumoMail >
  "Allow notifications" (or "Allow" on the prompt of a bundle id that has
  never asked). This was deliberately not scripted.
- The Dock badge is set through `NSApp.dockTile`; it needs a regular
  (Dock-visible) app and the badge permission of the same prompt.
- An ad-hoc signature has no stable identity for the Keychain (see below);
  for notifications the bundle id is what counts.

### Clipboard

- No entitlement needed. Codes are written with `public.utf8-plain-text`
  plus `org.nspasteboard.ConcealedType` and `org.nspasteboard.TransientType`
  (verified in the demo output and in tests on private pasteboards).
- The in-process auto-clear compares `changeCount`; the general pasteboard
  is never read by the app.

### Clipboard watchdog and termination signals (R3, C1)

Problem: a copied code stayed on the clipboard when the app was killed or
crashed. Two mechanisms now cover it.

**Signals** (`signals::install`): `SIGTERM`, `SIGINT` and `SIGHUP` no longer
kill the process on the spot. The handler writes one byte to a pipe; a
watcher thread clears the guarded code (`Clipboard::clear_on_exit`), then
publishes `PlatformEvent::Terminating`, and after a grace period (3 s by
default) ends the process with status `128 + signal` if the app has not
quit by itself. Nothing but `write` runs inside the signal handler.

**Watchdog** (`Pasteboard::arm_watchdog`, `watchdog::run`): a helper process
started right after a concealed copy, in its own session (`setsid`), with
stdout and stderr on `/dev/null`. It gets one line of JSON on stdin
(`ClipboardWatch`: app pid, change count, SHA-256 of the code, deadline) and
polls four times a second:

- the pasteboard's change count differs: exit, hands off;
- `disarm` arrived on stdin while the app is alive: exit;
- the app is gone (the helper's parent pid is no longer the app: exact and
  immune to pid reuse, because the helper is the app's direct child), or
  the deadline passed: clear, **only if** the change count still matches
  and the SHA-256 of the pasteboard's string equals the one it was given;
  then exit.

The code is never in argv, the environment, a file or a log; the helper has
no logging at all. The helper never outlives the deadline (hard cap 15
minutes whatever the JSON says).

Which helper is started (`WatchdogHelper::locate`):
`rumomail-clipboard-watchdog` next to the running executable (the bundle's
`Contents/MacOS`, shipped by `scripts/bundle.sh`; `target/<profile>` under
`cargo run`), else the app's own binary with `--clipboard-watchdog` when the
executable is called `rumomail` (needs `watchdog::run_if_requested()` first in
`main`), else nothing is armed.

Reading the general pasteboard from a background process can put a privacy
alert in front of the user on current macOS. The helper asks
`-[NSPasteboard accessBehavior]` (macOS 15.4+) first and reads only when it
answers "always allow"; otherwise the digest check is skipped and the change
count alone decides (which is what the in-process timer has always relied
on). On this machine a command-line process is answered "always allow" (2)
for both the general and a named pasteboard.

Verified:

- `tests/clipboard_watchdog.rs` (7 tests, real processes, private
  pasteboards): `kill -9` of the holder clears the code in well under 3 s
  with a deadline 2 minutes away; something the user copied in the meantime
  survives the crash; the deadline clears while the holder is alive but
  stuck; a disarmed helper exits and touches nothing; `SIGTERM` clears
  before the app hears `Terminating` and the app exits 0; `SIGINT` on an app
  that does not quit clears at once and exits 130 after the grace period;
  a second copy replaces the watch; no helper process is left behind in any
  case; the helper's `ps` output contains no code.
- In a Developer ID signed, hardened-runtime bundle
  (`demo-bundle.sh --team-id … --sign …`, then `platform_demo --watchdog
  --private-clipboard`): `kill -9` cleared the pasteboard after 0.3 s,
  `kill -TERM` after 0.06 s; afterwards neither the demo nor the helper was
  running.

Not verified: the helper against the **general** pasteboard (every run used
a private, named pasteboard so the user's clipboard was left alone; the code
path differs only in the pasteboard's name), and the watchdog inside the
real `RumoMail.app` (needs the app-side wiring below).

### Keychain

- Generic passwords in the login keychain work from an unsigned test binary
  (the round-trip test passes). With an ad-hoc signature the keychain ACL is
  bound to the binary's hash, so after each rebuild macOS may ask the user to
  allow access to existing items. A Developer ID signature makes this stable.

### Notch popup

- No entitlement or permission needed. The panel is a borderless,
  non-activating `NSPanel` at window level 27 (`NSMainMenuWindowLevel + 3`,
  `notch::PANEL_LEVEL`), on all Spaces, and never key or main.
- **R3, focus proven.** `platform_demo --regular` (a regular, Dock-visible
  app like RumoMail), started in the background from the signed bundle while
  another app was frontmost:

  | | frontmost app | demo active | demo has key window | panel |
  | --- | --- | --- | --- | --- |
  | before | the other app | no | no | not created |
  | during | the other app | no | no | visible, level 27, non-activating, cannot become key or main, not key |
  | after | the other app | no | no | hidden |

  `lsappinfo front`, sampled every 250 ms for 15 s around the popup,
  reported the same frontmost app in all 60 samples. The frontmost app's
  own key window cannot be inspected from outside without the
  Accessibility permission; that the frontmost application never changed
  and that the demo never became active or key is what was measured.
- Automated: `tests/appkit_main_thread.rs` (own `main`, real main thread)
  shows the popup and asserts the panel's level (also as the window server
  reports it through `CGWindowListCopyWindowInfo`), the non-activating
  style, `canBecomeKey/Main == NO`, that the process is not active, has no
  key window and is not the frontmost app before, during or after, and
  that the popup closes and reports `Dismissed`.
  Without a display the window checks are skipped with a printed note.
- Notch geometry comes from `NSScreen.auxiliaryTopLeftArea/TopRightArea` and
  `safeAreaInsets`. On this machine: screen 1800x1169 pt, notch 220x38 pt,
  menu bar 39 pt. Screens without a notch get a pill under the menu bar;
  `Placement::ForcePill` shows that on any screen.
- Not done this round: restyling the pill as a glass panel (G1). The notch
  shape itself has to stay black to merge with the camera housing.

### Widget (WidgetKit)

Built with `swiftc` only; no Xcode project.

Verified:

- `apple/RumoMailWidget/build.sh appex` produces a sandboxed `.appex` (entry
  point `_NSExtensionMain`, `NSExtensionPointIdentifier`
  `com.apple.widgetkit-extension`), ad-hoc or team signed.
- Embedded in `Contents/PlugIns` and registered, it is listed by
  `pluginkit -m -A -D -v -i <bundle id>.widget`, and `chronod` logs the
  extension as added/updated.
- **R3, App Group with a real team id.** App and extension signed with
  `com.apple.security.application-groups = [7UNZ734ZYN.com.rumomail.app]`:
  - The app must obtain the container from
    `-[NSFileManager containerURLForSecurityApplicationGroupIdentifier:]`.
    Creating `~/Library/Group Containers/<group>/` by hand fails with
    `Operation not permitted (os error 1)` even for a correctly entitled
    app. That was a bug in `default_snapshot_path` (it built the path by
    hand); fixed in `widget::group_container`. With the fix the signed demo
    wrote `~/Library/Group Containers/7UNZ734ZYN.com.rumomail.app/widget-snapshot.json`.
  - A probe signed with exactly the extension's entitlements (App Sandbox +
    the group) read that snapshot (1547 bytes, 2 accounts, 15 unread), and
    was denied listing `~/Documents` and
    `~/Library/Application Support/Romail`. (A group member may also write
    to the container; the extension has no code that does.)
  - The bridge works from the signed bundle: the system logged
    `reloadTimelines(ofKind:) - reloaded timelines of kind 'RumoMailWidget'`.
  - The widget's own views render that snapshot
    (`build.sh preview <snapshot.json> <dir>` draws small, medium and large
    in light and dark without WidgetKit).
- The ad-hoc fallback (sandbox exception for one file) was verified in
  round 2 with the same kind of probe.

Not verified:

- **The widget in the gallery or on the desktop.** `chronod` only starts a
  third-party extension when a person opens the gallery or has placed the
  widget; no extension process was started by registration alone, with
  either signature. `chronod` still logs `Requested to add extension, but
  purging instead because we shouldn't cache it` for the Developer ID build
  too, so that line is not about ad-hoc signing; whether it has any visible
  effect is unknown. An attempt to open the gallery by UI automation was
  given up (the context menu could not be driven reliably) and nothing was
  changed on the desktop. To check by hand: build and register
  (`scripts/bundle.sh --team-id … --sign … --register`), run the app once so
  a snapshot exists, right-click a desktop widget or the desktop, "Edit
  Widgets…", and look for "RumoMail".
- `--demo` in the app does not write a snapshot yet (the app decides that,
  see section 4; `SnapshotWriter::for_demo` now makes it safe).

The ad-hoc fallback uses a temporary-exception entitlement. That is fine for
local builds and Developer ID distribution, but the Mac App Store would
reject it; the App Group route has no such limit.

### Print / save as PDF (R3)

- `AppKitPrinter` lays the conversation out as an attributed string in an
  off-screen `NSTextView` and runs `NSPrintOperation`; the standard panel's
  PDF menu gives "Save as PDF". The input is the reader's sanitised
  `RenderedBody`; there is no HTML import and no web view, so **nothing
  remote can be loaded**. Unloaded images print as a placeholder line, link
  targets are printed after the link text (bounded to 96 characters),
  control characters and bidirectional overrides are removed, and the job
  title (the PDF's default file name) is made safe for the file system.
- No entitlement is needed: `com.apple.security.print` only exists inside
  the App Sandbox.
- Verified: `write_pdf` (same layout and pagination, no panel) produced a
  multi-page, text-only PDF whose text, read back with PDFKit, contains
  every part of the document (`tests/appkit_main_thread.rs`); also from the
  hardened-runtime bundle (`platform_demo --print-pdf`).
- Not verified: the interactive print panel (it needs a person; it is the
  same operation with `showsPrintPanel = true`, run as a sheet on the key
  window).

### Wake, network and focus observers (R3)

- `ActivityObserver::install(events, options)` publishes
  `PlatformEvent::SystemActivity`: `Woke` from
  `NSWorkspace.didWakeNotification`, `NetworkChanged` from an
  `nw_path_monitor` (only when the new path is usable, once per burst, 1.5 s
  after the last update), and optionally `Focused` / `Unfocused` from
  `NSApplication.didBecomeActive / didResignActive` (off by default because
  the shell reports window focus itself).
- Verified: the observers deliver when the notifications are posted by name,
  stop when the observer is dropped, and the path monitor reports the
  current state within 0.4 s (`tests/appkit_main_thread.rs`); the debounce
  rules are unit-tested (`activity::PathTracker`).
- Not verified: a real sleep/wake cycle and a real network change (neither
  can be produced from a test without disturbing the machine).

### System appearance (R3)

- `SystemAppearanceSource` reads dark/light (`AppleInterfaceStyle` in the
  global defaults), the accent colour (`NSColor.controlAccentColor`
  resolved for that appearance, as `#rrggbb`) and Reduce Transparency /
  Increase Contrast / Reduce Motion (`NSWorkspace`), and publishes
  `PlatformEvent::AppearanceChanged` when the system announces a change.
- Verified: the live read on this machine (any thread, no bundle).
- Not verified: the change notifications (toggling the system appearance or
  an accessibility setting was not done on the user's machine).

### `rumomail://` URLs

- The scheme is registered by `CFBundleURLTypes` in the app's `Info.plist`.
  GPUI already receives the URLs (`App::on_open_urls`); pass them to
  `urls::dispatch`. `urls::install_apple_event_handler` exists for hosts
  without GPUI (the demo) and must not be installed next to GPUI's handler.
- Parsing is `rumomail_core::deeplink::DeepLink`; anything else is dropped.

## 3. What `scripts/bundle.sh` does

Parameters: `--team-id <TEAMID>` (optional), `--sign <identity>` (default
`-`, ad-hoc), `--no-timestamp`, version and build number, `--register`.
`crates/rumomail-platform/demo-bundle.sh --with-widget [--team-id … --sign …]`
is a working miniature of these steps.

1. Build the binaries (`cargo build --release -p rumomail-app -p rumomail-mcp
   -p rumomail-platform --bins`), create
   `RumoMail.app/Contents/{MacOS,Resources,PlugIns,Frameworks}` and copy
   `rumomail`, `rumomail-mcp` and `rumomail-clipboard-watchdog` to
   `Contents/MacOS/`.
2. Icon: `assets/icon/AppIcon.icns` if it exists, else an iconset built from
   `assets/icon/AppIcon-1024.png`, else the placeholder drawn by
   `scripts/make-icon.py`. `assets/` (without `source/`, `prompts/` and
   Markdown files) is copied to `Contents/Resources/assets/`.
3. Write `Contents/Info.plist` with at least:
   - `CFBundleIdentifier` = `com.rumomail.app` (must equal
     `rumomail_core::platform::BUNDLE_ID`)
   - `CFBundleExecutable`, `CFBundleName`, `CFBundleDisplayName`,
     `CFBundlePackageType` = `APPL`
   - `CFBundleShortVersionString`, `CFBundleVersion`
   - `LSMinimumSystemVersion` = `13.0`, `NSHighResolutionCapable` = true
   - `CFBundleURLTypes` = one entry with `CFBundleURLName`
     `com.rumomail.app` and `CFBundleURLSchemes` = [`rumomail`]
   - `NSUserNotificationAlertStyle` = `alert` (asks for persistent alerts;
     the user can change it)
   - only with a team id: `RumoMailAppGroup` = `<TEAMID>.com.rumomail.app`
   - not `LSUIElement`: the Dock badge needs a regular app
4. Build the extension into the bundle. Its version and build number must
   equal the app's, and its bundle id must be the app's id plus a suffix:

   ```sh
   apple/RumoMailWidget/build.sh appex --out RumoMail.app/Contents/PlugIns \
       --bundle-id com.rumomail.app.widget --version "$VERSION" --build "$BUILD" \
       [--team-id "$TEAM_ID" --sign "$IDENTITY"] [--arch universal]
   ```

   The script signs the extension itself, with its sandbox entitlements.
5. Build the bridge into the bundle (`build.sh bridge --out
   RumoMail.app/Contents/Frameworks`). The Rust side looks for exactly
   `Contents/Frameworks/libRumoMailWidgetBridge.dylib`. Without it the widget
   still works but only refreshes every 15 minutes.
6. Sign nested code first (`rumomail-mcp`, `rumomail-clipboard-watchdog`), the
   app last, and **never with `--deep`**: `--deep` re-signs the extension
   with the app's entitlements and removes its sandbox, after which
   WidgetKit ignores it.
   - ad-hoc: `codesign --force --sign - --identifier com.rumomail.app RumoMail.app`
   - team: `codesign --force --options runtime --timestamp --sign "$IDENTITY"
     --entitlements app.entitlements RumoMail.app`, where `app.entitlements`
     contains `com.apple.security.application-groups` =
     [`<TEAMID>.com.rumomail.app`]. Verified (section 2): no provisioning
     profile and no hardened-runtime exception are needed.
7. Check: `codesign --verify --strict` on the app and both helpers, and
   `codesign -d --entitlements - RumoMail.app/Contents/PlugIns/RumoMailWidget.appex`
   must show `com.apple.security.app-sandbox`.
8. With `--register`: tell LaunchServices about the bundle (macOS does this
   on its own for apps in `/Applications`):

   ```sh
   LSREGISTER=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
   "$LSREGISTER" -f -R RumoMail.app
   pluginkit -m -A -D -v -i com.rumomail.app.widget   # must print one plug-in
   ```

   Two registered copies of the same bundle id (for example an old build
   directory) confuse PlugInKit; unregister stale ones with
   `lsregister -u <old.app>`.
9. For distribution only, and not done here: notarise and staple.

## 4. Wiring into the app

- **Events.** This crate publishes `NotificationActivated`,
  `AuthorizationChanged`, `NotchInteracted`, `DeepLinkOpened`,
  `ClipboardAutoClear`, and since round 3 `SystemActivity`,
  `AppearanceChanged` and `Terminating`, on the `EventBus<PlatformEvent>` it
  is given.
- **Clipboard watchdog (R3).** First thing in `main`, before the config, the
  database or a window:

  ```rust
  if rumomail_platform::watchdog::run_if_requested() { return; }
  ```

  (only needed for the fallback where the app binary is its own helper; the
  bundle ships the stand-alone helper). In the pipeline, right after
  `copy_concealed`: `clipboard.arm_watchdog(token, now + auto_clear_secs)`.
  `auto_clear` disarms the helper itself when its timer ran. A new
  `copy_concealed` or `copy_text` on the same `Pasteboard` disarms the old
  watch, so after "copy again" from the notch popup the pipeline must arm
  again. When auto-clear is off, do not arm.
- **Signals (R3).** Once at start-up:
  `let termination = rumomail_platform::signals::install(events.clone())?;`
  After each concealed copy `termination.guard_clipboard(clipboard, token)`;
  when the code was cleared `termination.release_clipboard()`. React to
  `PlatformEvent::Terminating` by flushing and quitting (the code is already
  gone by then); the process is ended after 3 s regardless
  (`set_grace` changes that). On the ordinary quit path (`cmd-q`) call
  `termination.clear_outstanding()`.
- **Activity (R3).** `ActivityObserver::install(events.clone(),
  ActivityOptions::default())`, keep the value alive, and forward
  `PlatformEvent::SystemActivity { activity }` to
  `MailService::note_activity(activity)`. Use `ActivityOptions::all()` only
  if the shell does not report focus itself.
- **Appearance (R3).** `SystemAppearanceSource::new(Some(events.clone()))` is
  the `AppearanceSource`; rebuild the theme on
  `PlatformEvent::AppearanceChanged`.
- **Printing (R3).** `AppKitPrinter::new()` is the `Printer`; `print` may be
  called from any thread and returns at once.
- **Notifications.** Create one `UserNotifier::new(events)` early in start-up
  (it installs the delegate, which must exist before the app finishes
  launching so that a click on a notification that starts the app is
  delivered). Call `request_authorization()` from a user-visible moment:
  the prompt is easy to miss and an unanswered one counts as "not allowed"
  (section 2), so ask while the user is looking, and when the status is
  `Denied` say where to change it (System Settings > Notifications > RumoMail).
  `post_code` never puts the code in the notification unless
  `CodeNotification::code` is set by the caller.
- **One-time codes.** `otp::Extractor` implements `OneTimeCodeScanner`; it
  is pure and fast enough for the sync thread. Use
  `rumomail_platform::otp::redact` rather than `rumomail_core::otp::redact_code`
  to hide a code in text: the core function does not match codes written
  with full-width or Arabic-Indic digits or with zero-width characters.
- **Notch.** `NotchPanel::new(events).with_clipboard(clipboard)`; `show` and
  `dismiss` may be called from any thread. A click on the code copies it
  again (`NotchInteraction::CopyAgain`); a click elsewhere reports `Open`.
- **Clipboard.** `Pasteboard::general()`, then
  `auto_clear(clipboard, token, delay, Some(events))` when the user enabled
  auto-clear; keep the returned handle to cancel.
- **Widget.** `SnapshotWriter::for_current_bundle()` picks the App Group
  container when the bundle declares `RumoMailAppGroup`, else
  `~/Library/Application Support/Romail/widget-snapshot.json`. Both are
  fixed places (the extension reads nowhere else), so they do not follow a
  custom data directory. For `--demo` use `SnapshotWriter::for_demo()`: it
  returns a writer to the same place only when no real snapshot is there
  (it marks what it writes with a `widget-snapshot.json.demo` file, a real
  writer removes the mark, and a demo writer never overwrites an unmarked
  snapshot), so a demo can show the widget with sample data without ever
  replacing a real account's. An instance with a custom data directory that
  is not a demo should still not write at all. Build the snapshot with
  `widget::build_snapshot`, which blanks the snippet and redacts the subject
  of any thread in which the extractor finds a code. Call `clear()` when the
  last account signs out.
- **URLs.** Pass the URLs GPUI hands to `App::on_open_urls` to
  `urls::dispatch(&urls, &events)`.
- **Tests.** `fake::{FakeClipboard, FakeNotch, FakeNotifier, FakeWidgetWriter,
  FakePrinter, FakeAppearance}`. `FakeClipboard` records `arm_watchdog` /
  `disarm_watchdog` and has `simulate_app_death()`.

## 5. Trying it

```sh
# popup + clipboard (no bundle; notifications report Unavailable)
cargo run -p rumomail-platform --example platform_demo
cargo run -p rumomail-platform --example platform_demo -- --pill   # non-notch look
cargo run -p rumomail-platform --example platform_demo -- --mail   # new-mail popup

# focus check: start in the background as a regular app and read the
# "focus (before|during|after)" lines
crates/rumomail-platform/demo-bundle.sh --background -- --regular --private-clipboard --no-notification

# watchdog: start, then `kill -9 <pid>` (or `kill -TERM`); the private
# pasteboard named in the log is empty a moment later
crates/rumomail-platform/demo-bundle.sh --no-run
target/platform-demo/RumoMailPlatformDemo.app/Contents/MacOS/platform_demo \
    --watchdog --private-clipboard --no-notification --seconds 40

# as a Developer ID signed app with the App Group: notifications, bridge,
# widget registration, snapshot in the group container
crates/rumomail-platform/demo-bundle.sh --with-widget \
    --team-id <TEAMID> --sign "Developer ID Application: … (<TEAMID>)" -- --widget
crates/rumomail-platform/demo-bundle.sh --unregister               # clean up again

# widget views as PNG files
apple/RumoMailWidget/build.sh preview [snapshot.json] [out-dir]

# a sample conversation as a PDF
cargo run -p rumomail-platform --example platform_demo -- --private-clipboard --print-pdf /tmp/out.pdf

# the tests that need the main thread (shows the popup for two seconds)
cargo test -p rumomail-platform --test appkit_main_thread
```

The demo copies a fake code to the real clipboard and clears it on exit;
`--private-clipboard` leaves the clipboard alone. `--widget` writes sample
data where the widget reads it, unless a real snapshot is there.
