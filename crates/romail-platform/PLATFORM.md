# romail-platform: macOS integration notes

What this crate needs from the app bundle, what was found by experiment on
signing and entitlements, and how to wire the pieces into the app.

Tested on macOS 27.2.1 (26B131), Xcode 27.3, Apple silicon MacBook Pro with a
notched built-in display, on 2026-12-18. Every "verified" below means it was
run on that machine; everything else is marked as not tested.

## 1. What is in here

| Piece | Where | Needs a bundle? |
| --- | --- | --- |
| One-time-code extractor | `src/otp/` (`Extractor`, `redact`) | no |
| Notch popup (AppKit panel) | `src/notch/` (`NotchPanel`) | no |
| Concealed clipboard + auto-clear | `src/clipboard.rs` (`Pasteboard`, `auto_clear`) | no |
| Keychain secret store | `src/keychain.rs` (`KeychainSecretStore`) | no |
| Notifications, Dock badge | `src/notifications/` (`UserNotifier`) | yes, signed |
| Widget snapshot + reload | `src/widget.rs` (`SnapshotWriter`, `build_snapshot`) | reload: yes |
| `romail://` URLs | `src/urls.rs` (`dispatch`, `parse_urls`) | scheme registration: yes |
| Test doubles | `src/fake.rs` | no |
| WidgetKit extension | `apple/RomailWidget/` (`build.sh appex`) | is one |
| WidgetCenter bridge | `apple/RomailWidgetBridge/` (`build.sh bridge`) | lives in one |

## 2. Findings

### Notifications (UNUserNotificationCenter)

- Outside an app bundle `UNUserNotificationCenter.current()` raises an
  Objective-C exception, so `UserNotifier` never touches it there and reports
  `NotificationAuthorization::Unavailable`. Verified under `cargo run`.
- **An ad-hoc signature is enough.** Verified with
  `crates/romail-platform/demo-bundle.sh`: the bundle is signed with
  `codesign --sign -`, the delegate and both categories register with
  `usernoted` (`setNotificationCategories: 2`, `handlesResponses: true`), the
  system permission prompt appears, and `add(request)` completes without
  error and is delivered to Notification Center.
- Not verified: a banner on screen and the action buttons (Archive, Mark as
  Read, Reply). Both need the user to click "Allow" on the permission prompt,
  which was left to the user. Until then macOS delivers with alert style
  "none". After the unanswered prompt went away the status read `Denied`; it
  can be changed in System Settings > Notifications.
- The Dock badge is set through `NSApp.dockTile`; it needs a regular
  (Dock-visible) app and the badge permission of the same prompt.
- An ad-hoc signature has no stable identity: macOS ties privacy decisions
  to the code signature, so a rebuilt ad-hoc app may be asked again. A
  Developer ID signature avoids that.

### Clipboard

- No entitlement needed. Codes are written with `public.utf8-plain-text`
  plus `org.nspasteboard.ConcealedType` and `org.nspasteboard.TransientType`
  (verified in the demo output and in tests on private pasteboards).
- Auto-clear compares `changeCount`; the general pasteboard is never read.

### Keychain

- Generic passwords in the login keychain work from an unsigned test binary
  (the round-trip test passes). With an ad-hoc signature the keychain ACL is
  bound to the binary's hash, so after each rebuild macOS may ask the user to
  allow access to existing items. A Developer ID signature makes this stable.

### Notch popup

- No entitlement or permission needed. The panel is a borderless,
  non-activating `NSPanel` above the menu bar, on all Spaces, and never
  becomes key or main (verified: the frontmost app keeps focus).
- Notch geometry comes from `NSScreen.auxiliaryTopLeftArea/TopRightArea` and
  `safeAreaInsets`. On this machine: screen 1800x1169 pt, notch 220x38 pt,
  menu bar 39 pt. Screens without a notch get a pill under the menu bar;
  `Placement::ForcePill` shows that on any screen.

### Widget (WidgetKit)

Built with `swiftc` only; no Xcode project.

Verified with an ad-hoc signature:

- `apple/RomailWidget/build.sh appex` produces a sandboxed `.appex` (entry
  point `_NSExtensionMain`, `NSExtensionPointIdentifier`
  `com.apple.widgetkit-extension`).
- Embedded in `Contents/PlugIns` of an ad-hoc signed app and registered with
  `lsregister -f -R`, it is listed by
  `pluginkit -m -A -D -v -i <bundle id>.widget`, and `chronod` (the WidgetKit
  daemon) logs `Added extensions: [... <app id>::<app id>.widget ...]`.
- LaunchServices records the extension's entitlements, including the sandbox.
- The sandbox exception works: a probe signed ad-hoc with the widget's exact
  entitlements and running the widget's own loading code read
  `~/Library/Application Support/Romail/widget-snapshot.json`, and was denied
  listing that directory, reading a sibling file, reading `~/Documents`, and
  writing the snapshot.
- The bridge works: the ad-hoc signed app loaded
  `Contents/Frameworks/libRomailWidgetBridge.dylib` and the system logged
  `reloadTimelines(ofKind:) - reloaded timelines of kind 'RomailWidget'`.
- The views render the snapshot the Rust writer produces
  (`build.sh preview <snapshot.json> <dir>` draws them to PNG files without
  WidgetKit).

Not verified:

- **The widget on screen in the widget gallery or on the desktop.** That
  needs the gallery to be opened and a widget placed by hand; `chronod` only
  starts the extension then. On registration `chronod` also logged
  `Requested to add extension, but purging instead because we shouldn't
  cache it`, which may only concern its descriptor cache for an app outside
  `/Applications`, or may mean an ad-hoc widget is not offered. To check:
  run `demo-bundle.sh --with-widget -- --widget`, right-click the desktop,
  "Edit Widgets...", and look for "Romail Platform Demo".
- Anything with a real team id (see below).

What needs the user's Apple Developer team id:

- **App Group container.** The proper channel between app and widget is an
  App Group; its id must start with the team id
  (`<TEAMID>.sh.roder.romail`) and both app and extension must be signed by
  that team with the `com.apple.security.application-groups` entitlement.
  `build.sh appex --team-id <TEAMID> --sign "<identity>"` does this for the
  extension and records the group in its `Info.plist` (`RomailAppGroup`).
  The script path was exercised with a dummy team id (entitlement and plist
  key are written correctly); it was not run with a real identity.
- **Distribution.** Gatekeeper on another Mac needs Developer ID signing,
  the hardened runtime and notarisation.

A code-signing identity is present in this machine's keychain. It was not
used: every experiment here is ad-hoc.

The ad-hoc fallback uses a temporary-exception entitlement. That is fine for
local builds and Developer ID distribution, but the Mac App Store would
reject it; the App Group route has no such limit.

### `romail://` URLs

- The scheme is registered by `CFBundleURLTypes` in the app's `Info.plist`.
  GPUI already receives the URLs (`App::on_open_urls`); pass them to
  `urls::dispatch`. `urls::install_apple_event_handler` exists for hosts
  without GPUI (the demo) and must not be installed next to GPUI's handler.
- Parsing is `romail_core::deeplink::DeepLink`; anything else is dropped.

## 3. What `scripts/bundle.sh` must do

Parameters: `--team-id <TEAMID>` (optional), `--sign <identity>` (default
`-`, ad-hoc), version and build number.
`crates/romail-platform/demo-bundle.sh --with-widget` is a working miniature
of these steps.

1. Build the app binary (`cargo build --release`), create
   `Romail.app/Contents/{MacOS,Resources,PlugIns,Frameworks}` and copy the
   binary to `Contents/MacOS/`.
2. Write `Contents/Info.plist` with at least:
   - `CFBundleIdentifier` = `sh.roder.romail` (must equal
     `romail_core::platform::BUNDLE_ID`)
   - `CFBundleExecutable`, `CFBundleName`, `CFBundleDisplayName`,
     `CFBundlePackageType` = `APPL`
   - `CFBundleShortVersionString`, `CFBundleVersion`
   - `LSMinimumSystemVersion` = `14.0`, `NSHighResolutionCapable` = true
   - `CFBundleURLTypes` = one entry with `CFBundleURLName`
     `sh.roder.romail` and `CFBundleURLSchemes` = [`romail`]
   - `NSUserNotificationAlertStyle` = `alert` (asks for persistent alerts;
     the user can change it)
   - only with a team id: `RomailAppGroup` = `<TEAMID>.sh.roder.romail`
   - not `LSUIElement`: the Dock badge needs a regular app
3. Build the extension into the bundle. Its version and build number must
   equal the app's, and its bundle id must be the app's id plus a suffix:

   ```sh
   apple/RomailWidget/build.sh appex --out Romail.app/Contents/PlugIns \
       --bundle-id sh.roder.romail.widget --version "$VERSION" --build "$BUILD" \
       [--team-id "$TEAM_ID" --sign "$IDENTITY"] [--arch universal]
   ```

   The script signs the extension itself, with its sandbox entitlements.
4. Build the bridge into the bundle:

   ```sh
   apple/RomailWidget/build.sh bridge --out Romail.app/Contents/Frameworks \
       [--sign "$IDENTITY"] [--arch universal]
   ```

   The Rust side looks for exactly
   `Contents/Frameworks/libRomailWidgetBridge.dylib`. Without it the widget
   still works but only refreshes every 15 minutes.
5. Sign the app last, and **never with `--deep`**: `--deep` re-signs the
   extension with the app's entitlements and removes its sandbox, after
   which WidgetKit ignores it.
   - ad-hoc: `codesign --force --sign - --identifier sh.roder.romail Romail.app`
   - team: `codesign --force --options runtime --timestamp --sign "$IDENTITY"
     --entitlements app.entitlements Romail.app`, where `app.entitlements`
     contains `com.apple.security.application-groups` =
     [`<TEAMID>.sh.roder.romail`]. The app is not sandboxed. (Not tested
     here; if the hardened runtime refuses the group entitlement without a
     provisioning profile, embed a Developer ID profile that carries it.)
6. Check: `codesign --verify --strict Romail.app`, and
   `codesign -d --entitlements - Romail.app/Contents/PlugIns/RomailWidget.appex`
   must show `com.apple.security.app-sandbox`.
7. Register and check the widget (macOS does this on its own for apps in
   `/Applications`; the explicit call matters for build directories):

   ```sh
   LSREGISTER=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
   "$LSREGISTER" -f -R Romail.app
   pluginkit -m -A -D -v -i sh.roder.romail.widget   # must print one plug-in
   ```

   Two registered copies of the same bundle id (for example an old build
   directory) confuse PlugInKit; unregister stale ones with
   `lsregister -u <old.app>`.
8. For distribution only: notarise and staple.

## 4. Wiring into the app

- **Events.** This crate publishes only `NotificationActivated`,
  `AuthorizationChanged`, `NotchInteracted`, `DeepLinkOpened` and
  `ClipboardAutoClear` on the `EventBus<PlatformEvent>` it is given.
- **Notifications.** Create one `UserNotifier::new(events)` early in start-up
  (it installs the delegate, which must exist before the app finishes
  launching so that a click on a notification that starts the app is
  delivered). Call `request_authorization()` from a user-visible moment.
  `post_code` never puts the code in the notification unless
  `CodeNotification::code` is set by the caller.
- **One-time codes.** `otp::Extractor` implements `OneTimeCodeScanner`; it
  is pure and fast enough for the sync thread. Use
  `romail_platform::otp::redact` rather than `romail_core::otp::redact_code`
  to hide a code in text: the core function does not match codes written
  with full-width or Arabic-Indic digits or with zero-width characters.
- **Notch.** `NotchPanel::new(events).with_clipboard(clipboard)`; `show` and
  `dismiss` may be called from any thread. A click on the code copies it
  again (`NotchInteraction::CopyAgain`); a click elsewhere reports `Open`.
- **Clipboard.** `Pasteboard::general()`, then
  `auto_clear(clipboard, token, delay, Some(events))` when the user enabled
  auto-clear; keep the returned handle to cancel.
- **Widget.** `SnapshotWriter::for_current_bundle()` picks the App Group
  container when the bundle declares `RomailAppGroup`, else
  `~/Library/Application Support/Romail/widget-snapshot.json`. That fallback
  path is fixed (the extension's sandbox exception names it), so it does not
  follow a custom data directory: a demo or test instance must construct
  `SnapshotWriter::new(<other path>)` or not write at all, or it will
  overwrite the real widget's data. Build the snapshot with
  `widget::build_snapshot`, which blanks the snippet and redacts the subject
  of any thread in which the extractor finds a code. Call `clear()` when the
  last account signs out.
- **URLs.** Pass the URLs GPUI hands to `App::on_open_urls` to
  `urls::dispatch(&urls, &events)`.
- **Tests.** `fake::{FakeClipboard, FakeNotch, FakeNotifier, FakeWidgetWriter}`.

## 5. Trying it

```sh
# popup + clipboard (no bundle; notifications report Unavailable)
cargo run -p romail-platform --example platform_demo
cargo run -p romail-platform --example platform_demo -- --pill   # non-notch look
cargo run -p romail-platform --example platform_demo -- --mail   # new-mail popup

# as an ad-hoc signed app: notifications, bridge, widget registration
crates/romail-platform/demo-bundle.sh --with-widget -- --widget
crates/romail-platform/demo-bundle.sh --unregister               # clean up again

# widget views as PNG files
apple/RomailWidget/build.sh preview [snapshot.json] [out-dir]
```

The demo copies a fake code to the real clipboard and clears it on exit;
`--private-clipboard` leaves the clipboard alone. `--widget` writes sample
data to the real fallback snapshot path; delete the file afterwards if
Romail itself is not in use.
