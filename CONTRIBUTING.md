# Contributing to RumoMail

Thanks for helping. RumoMail is a native macOS mail client in Rust and
[GPUI](https://github.com/zed-industries/gpui). Read `ARCHITECTURE.md`
first: it is the contract between the crates, and its rules are enforced in
review.

## Setup

- macOS 13 or later, Xcode command line tools (`xcode-select --install`).
- The Rust toolchain pinned in `rust-toolchain.toml` (rustup installs it on
  the first build).

```sh
cargo build --workspace
cargo test --workspace          # unit, view and end-to-end tests (mock servers)
cargo run -p rumomail-app -- --demo   # the app on demo data in its own data folder
scripts/bundle.sh               # dist/RumoMail.app (ad-hoc signed)
```

## Rules that every change keeps

- **Never test against a real mailbox.** Tests use the mock Gmail API and the
  mock IMAP/SMTP servers in the repository; manual runs use `--demo`, which
  keeps its data apart from a real installation. Do not claim real-server
  verification you did not do.
- **Mail is untrusted input.** The HTML sanitiser's guarantees, link checks
  and size caps must not get weaker.
- **Secrets stay secret.** App passwords, OAuth tokens and one-time codes
  never reach logs, the AI integration, the MCP server, the widget or the
  canvas agent.
- **Performance budgets** (ARCHITECTURE.md section 6): cold start under
  300 ms, frames under 8.3 ms, idle CPU near zero, memory under 250 MB. No
  blocking work on the UI thread.
- **Tests are real:** no `#[ignore]`, no weakened assertions to get green.

## Before you open a pull request

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

CI (`.github/workflows/ci.yml`) runs the same commands. UI changes come
with a view test and, where it helps, a screenshot from `--demo`. Keep
commits focused and describe what you verified and how.

## Releases and updates

Releases are cut with `scripts/release.sh` (dry run by default) and the app
updates itself with Sparkle 2; see `docs/RELEASE.md`. Only maintainers
publish: the EdDSA signing key lives in a maintainer's login Keychain and is
never committed.

## Security

Please report vulnerabilities privately through GitHub's "Report a
vulnerability" (Security tab) rather than in a public issue.

## Licence

By contributing you agree that your contributions are licensed under the
MIT licence in `LICENSE`.
