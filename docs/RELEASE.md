# Release plan and auto-update (from the user, 2026-12-19)

Status: **round 4 prepares and dry-runs the release** (owner updater,
ARCHITECTURE.md sections 21.6 and 22). This round must **not** create a
GitHub release, push tags, change the repository's visibility, submit for
notarization or upload anything: `scripts/release.sh` defaults to a dry run
and the main session publishes after review. Local update tests use a
scratch bundle with its own bundle identifier and an appcast served from
127.0.0.1, never the user's running `dist/RumoMail.app` or their data.

## Goals

- A production build of RumoMail, signed with the local Developer ID identity
  (team 7UNZ734ZYN), published as a GitHub release on `PandelisZ/rumomail` so
  the user can send it to people.
- Open source: MIT licence (`LICENSE`, done), `CONTRIBUTING.md` (done), CI
  (`.github/workflows/ci.yml`, done), then make the repository public (the
  user's step; nothing here changes visibility).
- Notarize and staple when a `notarytool` keychain profile exists
  (`romail-notary`); otherwise publish signed-only and say so in the notes.

## Built-in auto-update (user request, 2026-12-19)

- Sparkle 2 (the standard macOS updater): `Sparkle.framework` embedded in
  `RumoMail.app/Contents/Frameworks`, `SPUStandardUpdaterController` driven
  from Rust through objc2, "Check for Updates…" in the app menu and command
  palette, and an "Automatically check / download" setting.
- Updates are verified with Sparkle's EdDSA signature plus the Developer ID
  signature. The private key stays in the user's login Keychain and is
  **never committed, printed or uploaded**; only the public key goes into
  Info.plist (`SUPublicEDKey`).
- The appcast (`appcast.xml`) is served over HTTPS from the repository;
  each enclosure points at the zip attached to the GitHub release.
- Updates never interrupt the user mid-compose: they install on quit or when
  the user chooses "Install and Relaunch"; drafts and the outbox are flushed
  first.

## What exists (round 4)

### Sparkle, vendored

`vendor/sparkle/` holds Sparkle **2.11.0** (only the framework without
headers or XPC services, `sign_update`, `generate_keys`, the licence). The
archive's SHA-256 was checked against the digest GitHub publishes for the
release asset, and the Swift-package zip of the same release against the
`checksum` in `Package.swift` at the tag; see `vendor/sparkle/README.md`.
Sparkle ships ad-hoc signed, so there is no upstream code signature to
verify; RumoMail re-signs everything. `scripts/appcast/fetch-sparkle.sh`
reproduces the folder from the digest-pinned archive (`--check` compares,
and CI runs it).

### Keys

- The EdDSA key pair was generated with
  `vendor/sparkle/bin/generate_keys --account sh.roder.romail` into the
  login Keychain (service `https://sparkle-project.org`, account
  `sh.roder.romail`, the bundle identifier of Romail 0.2.x; kept after the
  rename on purpose) on 2026-12-19. Only the public key is in the
  repository: `scripts/appcast/ed25519-public-key`
  (`6oTy2mKQ4mWLpy9Xo1SN6znJekzpnDWT7y95fQ36AhA=`).
- **Back it up.** Losing the private key means existing installs can never
  update again (Sparkle refuses anything not signed with the key in their
  Info.plist). Export it once to an offline, encrypted place:
  `vendor/sparkle/bin/generate_keys --account sh.roder.romail -x <file>`,
  then delete the file from disk.
- The first `sign_update --account sh.roder.romail` (a `--publish` or
  `--keychain-key` run) may show a Keychain prompt asking to let
  `sign_update` use the key: choose "Always Allow". Dry runs sign with a
  throwaway key and never touch the Keychain.

### The bundle (`scripts/bundle.sh`, section 3 and the signing steps)

- Info.plist: `SUFeedURL` =
  `https://raw.githubusercontent.com/PandelisZ/rumomail/main/appcast.xml`
  (`--feed-url` to change; https://rumomail.com/appcast.xml mirrors it),
  `SUPublicEDKey` from `scripts/appcast/ed25519-public-key`
  (`--ed-public-key`), `SUEnableAutomaticChecks` true,
  `SUAutomaticallyUpdate` false, `SUAllowsAutomaticUpdates` true (so the
  app's "download automatically" setting works independently of automatic
  checks). `--no-sparkle` builds without the updater.
- Signing (`scripts/appcast/sparkle.sh`): Sparkle's nested code is signed
  inside out with the app's identity, hardened runtime and timestamp, in
  Sparkle's documented order (XPC services when present, `Autoupdate`,
  `Updater.app`, the framework), then the helpers and the app; never
  `--deep`. `sparkle_verify` checks every piece verifies strictly and
  carries the app's team. Sparkle's licence is copied to
  `Contents/Resources/Licenses/Sparkle.txt`.
- The bundle grows by about 2.5 MB.

### The app side (`rumomail_platform::updater`, `rumomail_core::update`)

- `SparkleUpdater::start(hooks, config.updates)` loads the framework at run
  time (`NSBundle -load`, so `cargo run` and tests need nothing), creates
  `SPUStandardUpdaterController`, applies `[updates]` and starts it. Outside
  a bundle with Sparkle, `SUPublicEDKey` and `SUFeedURL`, the status is
  `Unavailable { reason }` and nothing panics.
- `check_now()` is "Check for Updates…" (Sparkle's own window);
  `configure()` applies `automatically_check` / `automatically_download`;
  `install_and_relaunch()` installs a background-downloaded update
  (`ReadyToInstall`); `status()` is kept current from Sparkle's delegate
  callbacks (`Idle`, `Checking`, `UpdateAvailable`, `ReadyToInstall`,
  `Failed`). A rejected signature reads "The update was rejected because
  its signature is not valid".
- Before every relaunch `UpdateHooks::prepare_to_install()` runs on the
  main thread (flush drafts and the outbox); returning `false` postpones
  the relaunch, and the update installs on quit or on
  `install_and_relaunch()`.
- Feed override for testing: `RUMOMAIL_UPDATE_FEED_URL` or
  `[updates] feed_url_override`, accepted only for `https://` or
  `http://` to a loopback host (`validate_feed_override`). Even an accepted
  override cannot install anything not signed with the Info.plist key.
- **Not in `--demo`:** Sparkle relaunches the bundle without its arguments,
  which would reopen the app on the user's real data; use
  `SparkleUpdater::unavailable("…")` there.

### Release script (`scripts/release.sh`)

`scripts/release.sh <x.y.z>` is a **dry run by default**: preconditions,
the version bump it would make, release build + bundle + Developer ID
signature into `dist/release/<version>/` (never `dist/RumoMail.app`),
notarization check (offline Keychain lookup of `romail-notary`), zip
(`ditto`) and signed DMG (`hdiutil`), EdDSA signature (throwaway key in a
dry run) verified with `sign_update --verify`, release notes with SHA-256
sums, `appcast.xml` with the new item, and the publish commands it would
run. `--publish` runs in the Release workflow
(`.github/workflows/release.yml`), or on a Mac that holds the signing
certificate, the `romail-notary` profile and the Sparkle key in its login
Keychain with `--publish --local` (an explicit opt-in; nothing secret leaves
the machine). Elsewhere it refuses. It also
refuses unless the tree is clean on `main`, asks for the version as confirmation (or `--yes`), bumps and tags,
notarizes + staples when the profile exists, signs with the real key,
pushes, creates the GitHub release with the zip and DMG, and only then
commits and pushes the appcast. It never changes repository visibility.

Build numbers (`CFBundleVersion`, `sparkle:version`) default to the number
of commits on `HEAD`, which only grows on `main`.

### Open-source readiness

- `LICENSE` (MIT, "The RumoMail authors": change the holder if wanted; the
  workspace manifest already says `license = "MIT"`), `CONTRIBUTING.md`,
  `.github/workflows/ci.yml` (fmt, clippy `-D warnings`, `cargo test
  --workspace` via cargo-nextest on Linux `boxduty-4x`; vendored Sparkle
  verified on `boxduty`). macOS runs only in `release.yml`: the full test
  suite on `macos-15`, then build, sign, notarize and publish.
- Secrets and PII scan of the whole history, repeated at the final gate
  (2026-12-19, all 27 commits on every local branch and tag, `gitleaks`
  8.30.1 `git --log-opts=--all` plus `gitleaks dir` on the tree, and
  targeted `git grep` over every revision for Google OAuth secrets and
  client IDs, access and refresh tokens, API keys, private keys,
  GitHub/Slack/OpenAI/AWS tokens, MCP and canvas run tokens, app-password
  shapes, e-mail addresses, phone numbers, home-folder paths, the signing
  identity and the team ID): **no secrets**. gitleaks' 5 hits are
  `token=` query parameters in fictional corpus URLs (`*.example`,
  base64 of `{"user":1}`-style JSON). What becomes public with the history:
  - the commit author and committer on every commit, "Pandelis Zembashis
    <p@ndel.is>" (already public for the commits on `origin/main`);
  - the Apple team ID `7UNZ734ZYN` in `scripts/release.sh`, `docs/RELEASE.md`
    and `crates/rumomail-platform/PLATFORM.md` (also inside every signed
    build); the identity's organisation name is not in the repository;
  - the GitHub owner `PandelisZ` in URLs (repository, feed);
  - the local path `/Users/pz/w/rumomail` (user name `pz`) in
    `crates/rumomail-app/tests/fixtures/mail_corpus/tools/render_harness.Cargo.toml`
    as committed in c7d3b36; the gate commit replaced it with
    `/path/to/rumomail`, but it stays in that commit unless history is
    rewritten before pushing;
  - scratch paths `/private/tmp/claude-501/...` in `docs/AUDIT.md` (no
    personal data);
  - the Sparkle EdDSA **public** key (intended).
  Every other e-mail address is a fixture (`*.example`, `x.org`-style and
  made-up provider addresses, brand `noreply@` senders in the one-time-code
  corpus) or the Sparkle licence's author address; the one phone number is
  the UK drama range `+44 7700 900123` in a scam-mail fixture; `GOCSPX-`,
  `ya29.` and `rumomail_mcp_` strings are placeholders and test values.
  Screenshots in `docs/screenshots` are `--demo` data.

## Verification (2026-12-19)

| What | How | Result |
|---|---|---|
| Find, download, verify, install, relaunch | `scripts/appcast/verify-local-update.sh`: harness bundle 0.2.0-test (build 200) and 0.2.1-test (201), Developer ID + hardened runtime, Sparkle signed as in `bundle.sh`, appcast and zip on 127.0.0.1, feed via `RUMOMAIL_UPDATE_FEED_URL`, background download + `install_and_relaunch()` | found, `ReadyToInstall`, `prepare_to_install` called, installed, relaunched process reports 0.2.1-test, installed bundle verifies |
| Same through Sparkle's UI | `--interactive`, "Install Update" then "Install and Relaunch" clicked through Sparkle's windows | relaunched into 0.2.1-test, `prepare_to_install` called |
| Tampered archive | modified app re-zipped, offered with the genuine signature | rejected (`SUInstallationError` wrapping `SUValidationError`), status "signature is not valid", 0.2.0-test kept, no relaunch |
| Foreign key | genuine archive signed with another EdDSA key | rejected the same way |
| Real bundle | `bundle.sh --team-id 7UNZ734ZYN --sign "Developer ID …"` into a scratch folder (not launched) | `codesign --verify --strict --deep` ok; Autoupdate, Updater.app, framework and app all hardened runtime, timestamped, team 7UNZ734ZYN; Info.plist keys present; `spctl`: "Unnotarized Developer ID" as expected. Ad-hoc and `--no-sparkle` builds verify too |
| Release dry run | `scripts/release.sh 0.2.0 --skip-build` | every local step passed; nothing pushed, tagged, uploaded or submitted |

The harness (`crates/rumomail-platform/examples/updater_harness.rs` →
`rumomail_platform::updater::harness`) runs the real `SparkleUpdater` in a
minimal AppKit app with its own bundle identifier
(`com.rumomail.app.updaterharness`), so the tests never touch RumoMail's
defaults, data or Keychain. The script removes the server, processes,
scratch folder, the harness's defaults and caches and its LaunchServices
registration on exit.

**Not verified:** the RumoMail binary itself installing an update and
relaunching (a relaunch outside `--demo` would open the user's data);
notarization (the `romail-notary` profile exists now, but nothing was
submitted); CI on GitHub's runners. The HTTPS feed on GitHub is public and
answered (see the final-gate dry run below).

## Final-gate dry run for 0.2.0 (19 Dec 2026, local `main` at the gate commit)

- `scripts/release.sh 0.2.0` (dry run) exited 0: `dist/release/0.2.0/`
  holds `RumoMail.app` (0.2.0, build 24, Developer ID, hardened runtime,
  Sparkle 2.11.0, `SUFeedURL` raw.githubusercontent.com, `SUPublicEDKey`
  as above; `codesign --verify --strict --deep` ok; `spctl`: Unnotarized
  Developer ID), `RumoMail-0.2.0.zip`, `RumoMail-0.2.0.dmg` (plain: `dmgbuild`
  was not on PATH, so no installer background), `SHA256SUMS`,
  `RELEASE_NOTES.md`, `appcast.xml`. The EdDSA signature is a throwaway
  key's. The `romail-notary` profile **exists**, so `--publish` will
  notarize and staple.
- `appcast.xml` there has one item, because local `main` has no
  `appcast.xml`: the 0.1.0 appcast lives on `origin/main` (addfe96).
  `appcast-merged-preview.xml` next to it is the 0.1.0 feed plus the 0.2.0
  item (build 24 > 17), what a publish from a `main` that contains
  `origin/main` would write.
- Release notes were generated from the last 20 commits, because `v0.1.0`
  is not an ancestor of local `main`; they list round 1 to 4 commit
  subjects and say "not notarized". Write proper notes (`--notes`).
- Launch: a scratch copy of the bundle opens in `--demo`; Check for
  Updates… there shows "Updates are off in the demo". A copy with the
  bundle identifier `com.rumomail.app.gatecheck` (re-signed with the same
  Developer ID so its Sparkle defaults stay apart from the installed
  app's), started without `--demo` on an empty scratch data directory
  with Canvas and picture lookups off, reached the live feed: "You're up to
  date! RumoMail 0.1.0 is currently the newest version available. (You are
  currently running version 0.2.0.)" Its defaults, caches and
  LaunchServices entries were removed afterwards.

**Before publishing 0.2.0:** local `main` (round 4) and `origin/main`
(b60dd8e release prep + addfe96 appcast) have diverged from 05379da; a
merge conflicts in `crates/rumomail-app/src/app.rs` (2 hunks),
`crates/rumomail-app/src/updates.rs` (4) and `crates/rumomail-core/src/config.rs`
(1). Merge (or rebase) first, so the published tree carries
`appcast.xml`, the release notes start at `v0.1.0` and the build number
keeps growing.

## Publishing checklist (main session)

1. Integrate the updater (menu, palette, Settings, hooks), commit.
2. Optional: `xcrun notarytool store-credentials romail-notary --apple-id
   <id> --team-id 7UNZ734ZYN`.
3. Back up the EdDSA private key (above).
4. `scripts/release.sh <version>` (dry run) and review
   `dist/release/<version>/`.
5. `gh workflow run release.yml -f version=<version>` (needs the secrets
   listed at the top of `.github/workflows/release.yml`: the Developer ID
   `.p12`, its password, the notarization Apple ID and app password, and the
   Sparkle EdDSA private key).
6. Make the repository public (the appcast URL needs it), or move the
   feed to GitHub Pages and rebuild with `--feed-url`.
7. The copy in `dist/RumoMail.app` predates Sparkle: install the first
   Sparkle-enabled release by hand once; later releases arrive by update.
