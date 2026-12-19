# Release plan (from the user, 2026-12-19)

Status: **round 4 prepares and dry-runs the release** (owner updater,
ARCHITECTURE.md sections 21.6 and 22). This round must **not** create a
GitHub release, push tags, change the repository's visibility, submit for
notarization or upload anything: `scripts/release.sh` defaults to a dry run
and the main session publishes after review. Local update tests use a copy
of the bundle in a scratch directory with `--demo` and an appcast served
from 127.0.0.1, never the user's running `dist/Romail.app` or their data.

## Goals

- A production build of Romail, signed with the local Developer ID identity
  (team 7UNZ734ZYN), published as a GitHub release on `PandelisZ/romail` so
  the user can send it to people.
- Open source: add a licence (MIT unless the user says otherwise) and make
  the repository public.
- Notarize and staple when a `notarytool` keychain profile exists
  (`romail-notary`); otherwise publish signed-only and say so in the notes.

## Built-in auto-update (user request, 2026-12-19)

- Use Sparkle 2 (the standard macOS updater): embed `Sparkle.framework` in
  `Romail.app/Contents/Frameworks`, drive `SPUStandardUpdaterController`
  from the Rust app through objc2, and add "Check for Updates…" to the app
  menu and command palette plus an "Automatically check / download" setting.
- Updates are verified with Sparkle's EdDSA signature (plus the Developer ID
  signature). Generate the EdDSA key pair locally with Sparkle's
  `generate_keys`; the **private key stays in the user's login Keychain and
  is never committed, printed or uploaded**; only the public key goes into
  Info.plist (`SUPublicEDKey`).
- The appcast (`appcast.xml`) is served over HTTPS from the repository
  (GitHub Pages or a raw file on the default branch); each enclosure points
  at the zip/DMG attached to the GitHub release. `SUFeedURL` in Info.plist.
- `scripts/release.sh` does the whole thing: bump version/build, release
  build, bundle + sign (hardened runtime, Sparkle's XPC services signed
  correctly), notarize + staple if configured, zip/DMG, `sign_update`,
  update the appcast, create the GitHub release with notes, push.
- Verify for real: install version N, publish N+1 to a test channel (or a
  local appcast served from 127.0.0.1), and confirm the app finds, verifies,
  installs and relaunches into N+1; confirm a tampered archive is rejected.
- Updates never interrupt the user mid-compose: install on quit or when the
  user chooses "Install and Relaunch"; drafts and the outbox are flushed
  first.
