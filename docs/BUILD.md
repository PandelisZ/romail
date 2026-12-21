# Building RumoMail

[Back to RumoMail](../README.md) · [Contributing](../CONTRIBUTING.md) · [Test results](VERIFICATION.md)

Run these commands from the repository root.

## macOS

The app targets macOS 13 or later. Install the Xcode command line tools
with `xcode-select --install` for the widget and signing. On the first build,
`rustup` installs the toolchain pinned in `rust-toolchain.toml`.

```sh
cargo build --release              # target/release/rumomail
cargo test --workspace             # unit, view and end-to-end tests
scripts/bundle.sh                  # dist/RumoMail.app
```

`scripts/bundle.sh` builds the release binaries, copies the app icon
(`assets/app-icon/AppIcon.icns`) and the bundled art, writes `Info.plist`, builds the widget extension and its reload bridge into
the bundle, copies the `rumomail-mcp` bridge and the clipboard watchdog next to the app
binary and signs everything ad-hoc. `scripts/bundle.sh --help` lists the options
(`--team-id`, `--sign`, `--version`, `--build`, `--no-widget`,
`--register`).

Notifications, the widget and the `rumomail://` link scheme need the bundled
app: macOS ties all three to a bundle identifier. The bare binary from
`cargo run` works for everything else and says so in the log.

## Windows x64

Build from the Visual Studio Developer PowerShell with the C++ Build Tools,
a Windows SDK that includes `fxc.exe`, CMake, NASM, and `rustup` available.

```powershell
cargo build --locked --release --workspace --target x86_64-pc-windows-msvc
.\target\x86_64-pc-windows-msvc\release\rumomail.exe --demo
```

The release executable opens as a Windows desktop app. Windows uses Ctrl for
the Command [shortcuts](GUIDE.md#keys) and stores account secrets in Windows
Credential Manager.

## How it is built

[ARCHITECTURE.md](../ARCHITECTURE.md) describes the design and the contracts between the crates.

| Crate | Role |
| --- | --- |
| `rumomail-core` | Types and traits everything else agrees on |
| `rumomail-store` | SQLite cache (WAL, FTS5), outbox, settings |
| `rumomail-gmail` | OAuth, Gmail REST, the backend-neutral sync engine and outbox worker, mock Gmail server |
| `rumomail-imap` | IMAP + SMTP backend (IDLE, Gmail extensions, app passwords, XOAUTH2), mock IMAP/SMTP server |
| `rumomail-ai` | Roder engine, prompts, sandboxing |
| `rumomail-mcp` | MCP server and the `rumomail-mcp` stdio bridge |
| `rumomail-platform` | Notifications, clipboard and its watchdog, notch popup, widget snapshot, Keychain, signals, sleep/wake/power observers, printing |
| `rumomail-app` | The GPUI application; `src/integration` wires the rest together |

[The UI guide](../crates/rumomail-app/UI_GUIDE.md) covers the views.
[The platform guide](../crates/rumomail-platform/PLATFORM.md) explains macOS signing and widget integration. The Swift sources live in [apple/](../apple/).
