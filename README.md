[![Romail — Fast mail. Full focus. An orange envelope opens to reveal the inbox in dark mode.](docs/romail-banner.jpg)](https://pandelisz.github.io/romail/)

# Romail

**A free, open-source Gmail app for Mac.** Search across accounts, reply from the keyboard and keep working when the connection drops.

**[Download for Mac](https://github.com/PandelisZ/romail/releases/latest)** · [Take the tour](https://pandelisz.github.io/romail/#tour) · [Try the shortcuts](https://pandelisz.github.io/romail/#shortcuts) · [What’s new](https://pandelisz.github.io/romail/changelog/) · [Guides](https://pandelisz.github.io/romail/docs/) · [Setup](https://pandelisz.github.io/romail/gmail-setup/) · [Build from source](#build)

[Version 0.2.1](https://github.com/PandelisZ/romail/releases/tag/v0.2.1) is signed and notarized for **Apple silicon Macs running macOS 14 or later**.

## Find the message you came for

A reply from a friend can land between a receipt and fifty updates from a busy team. We built Romail so you can find that reply, give it your attention and get back to your day.

- **Start with your mail already on screen.** Romail opens the inbox stored on your Mac. Archive a thread and it moves immediately. Gmail catches up in the background.
- **Follow one project across accounts.** Give work and personal messages a shared label. Search downloaded mail offline, or search Gmail for older threads when you’re connected.
- **Decide what gets your attention.** Snooze a thread until you have the answer, mute a busy conversation or set quiet hours for individual accounts.
- **Write now, send later.** Format a reply, schedule delivery and check the Outbox for anything that needs another try.

[![Romail in light mode, with three Gmail accounts, shared labels and a hiring conversation open](docs/screenshots/theme/light-on-bright-inbox.png)](docs/screenshots/theme/light-on-bright-inbox.png)

On Mac, [reply from a notification, check the widget or copy a sign-in code](docs/GUIDE.md#notifications-codes-widget) without switching away from what you’re doing.

## Use it with Gmail

1. Download the `.dmg`, open it and drag **Romail** into **Applications**.
2. Turn on 2-Step Verification in your Google Account and [create an app password](https://myaccount.google.com/apppasswords) for Romail.
3. Open Romail, choose **Add Account** and enter your Gmail address and the app password. Keep your regular Google password private.

Some work and school accounts [restrict app passwords](https://support.google.com/accounts/answer/185833). Check [compatibility and limitations](#limitations) before switching.

### With the Gmail API and your own OAuth client

If you prefer browser sign-in or need Gmail filters and vacation replies, [set up your own Google Cloud project](docs/GUIDE.md#with-the-gmail-api-and-your-own-oauth-client). Romail doesn’t ship with Google credentials.

### Try it without a Google account

Quit Romail first, then run this in Terminal to explore three sample inboxes. Demo mail lives separately from your accounts and resets each time.

```sh
open /Applications/Romail.app --args --demo
```

## A minute at the keyboard

Press <kbd>J</kbd> to move to the next conversation, <kbd>Enter</kbd> to open it and <kbd>R</kbd> to reply. Back in the list, press <kbd>E</kbd> to archive. Changed your mind? <kbd>Z</kbd> brings it back.

| To do this | Press |
| --- | --- |
| Search mail | <kbd>/</kbd> |
| Find a command by name | <kbd>⌘</kbd> + <kbd>K</kbd> |
| Switch accounts | <kbd>⌘</kbd> + <kbd>1</kbd> through <kbd>9</kbd> |
| Return to all accounts | <kbd>⌘</kbd> + <kbd>0</kbd> |
| Snooze or mute a thread | <kbd>H</kbd> or <kbd>M</kbd> |
| Compose a message | <kbd>C</kbd> |
| Schedule a send | <kbd>⌘</kbd> + <kbd>Shift</kbd> + <kbd>Enter</kbd> |
| See every shortcut | <kbd>?</kbd> |

[Browse the shortcut list](docs/GUIDE.md#keys) or change the keys in Settings.

## Your mail and privacy

Romail connects directly to Gmail, stores your app password in macOS Keychain and keeps a searchable copy of synced mail on your Mac. Remote images load by default and can tell senders when you open a message. Turn off **Load remote images** in **Settings → Reading** to block them.

**AI is optional.** [Roder](https://roder.sh) powers summaries, draft replies and the [Canvas daily briefing](docs/GUIDE.md#the-canvas). These features can send mail content to your chosen model provider. Canvas can change mail and run shell commands without asking each time. Review [how Canvas works](docs/CANVAS.md) before enabling it. The separate [MCP server](docs/GUIDE.md#agents-mcp) is off by default.

## Limitations

- **Gmail compatibility.** Sign-in, sync, sending and search have automated coverage against local test servers. We haven’t verified those flows with a live Gmail account for 0.2.1.
- **Scheduled mail.** Keep Romail running and online for on-time delivery. If the app is closed, scheduled sends and snoozed threads wait until it opens again.

[Full compatibility notes](docs/GUIDE.md#limitations) · [Report a problem](https://github.com/PandelisZ/romail/issues)

## Build

Romail uses [Rust](https://www.rust-lang.org/), [GPUI](https://github.com/zed-industries/gpui) and SQLite. On macOS, install Rust with [rustup](https://rustup.rs/) and the Xcode command line tools. Run the following from the repository root.

```sh
cargo run --release -p romail-app -- --demo
```

Run `cargo test --workspace` for the test suite or `scripts/bundle.sh` to create `dist/Romail.app`. The source build targets macOS 13 and later. [Windows x64 build instructions](docs/BUILD.md#windows-x64) are also available.

[Build guide](docs/BUILD.md) · [Architecture](ARCHITECTURE.md) · [Test results and benchmarks](docs/VERIFICATION.md) · [Website development](website/README.md)

## Contributing

[Open an issue](https://github.com/PandelisZ/romail/issues) with the steps to reproduce a bug, your Romail version and your OS version. Please remove email addresses, message contents and sign-in codes from screenshots. For code changes, start with the [contributing guide](CONTRIBUTING.md).

Released under the [MIT licence](LICENSE).
