# Sparkle (vendored)

RumoMail's updater is [Sparkle 2](https://sparkle-project.org). This folder
holds only what RumoMail needs from the official release archive:

| Path | Use |
|---|---|
| `Sparkle.framework` | embedded in `RumoMail.app/Contents/Frameworks` by `scripts/bundle.sh` and loaded at run time by `rumomail_platform::updater` (Headers, PrivateHeaders, Modules and XPCServices removed: RumoMail does not compile against the framework and is not sandboxed) |
| `bin/sign_update` | EdDSA-signs release archives (`scripts/release.sh`) |
| `bin/generate_keys` | creates the EdDSA key pair in the login Keychain, once (account `sh.roder.romail`, kept from Romail 0.2.x) |
| `LICENSE` | Sparkle's licence and its third-party notices; also copied into the app bundle |
| `VERSION` | the vendored version |

- **Version:** 2.11.0 (tag `2.11.0`, commit `bef2743ccad93e1c04e70c44cd80252d90d2637f`, published 2026-12-13)
- **Source:** https://github.com/sparkle-project/Sparkle/releases/download/2.11.0/Sparkle-2.11.0.tar.xz
- **SHA-256** of `Sparkle-2.11.0.tar.xz`: `34940e60a4f8a0b1c3bcbb8a6ecc15a0708b55d0b667e9a3bfc732df354bb89e`
  (matches the digest GitHub reports for the release asset)
- **SHA-256** of `Sparkle-for-Swift-Package-Manager.zip` from the same release:
  `f5328479d1cc4474e22ee872b4bba05f1db736490aedf9edfa50cf07f98a6c15`, equal to the
  `checksum` in `Package.swift` at tag `2.11.0` (the project's own published checksum)
- Sparkle ships its framework ad-hoc signed (no team identifier), so there
  is no upstream code signature to check beyond these digests;
  `scripts/bundle.sh` re-signs every piece with RumoMail's identity.

Reproduce or check this folder with `scripts/appcast/fetch-sparkle.sh`
(`--check` compares the vendored copy with a fresh, digest-verified
extraction). To upgrade, follow the comment at the top of that script.
