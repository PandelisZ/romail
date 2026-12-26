[![RumoMail — Fast mail. Full focus. An orange envelope opens to reveal the inbox in dark mode.](docs/rumomail-banner.jpg)](https://rumomail.com/)

# RumoMail

**A free, open-source Gmail app for Mac.** Search across accounts, reply from the keyboard and keep working when the connection drops.

**[Download for Mac](https://rumomail.com/download)** · [Take the tour](https://rumomail.com/#tour) · [Try the shortcuts](https://rumomail.com/#shortcuts) · [What’s new](https://rumomail.com/changelog/) · [Guides](https://rumomail.com/docs/) · [Setup](https://rumomail.com/gmail-setup/) · [Build from source](#build)

[Version 0.2.1](https://github.com/PandelisZ/rumomail/releases/tag/v0.2.1) is signed and notarized for **Apple silicon Macs running macOS 14 or later**.

## Find the message you came for

A reply from a friend can land between a receipt and fifty updates from a busy team. We built RumoMail so you can find that reply, give it your attention and get back to your day.

- **Start with your mail already on screen.** RumoMail opens the inbox stored on your Mac. Archive a thread and it moves immediately. Gmail catches up in the background.
- **Follow one project across accounts.** Give work and personal messages a shared label. Search downloaded mail offline, or search Gmail for older threads when you’re connected.
- **Read your inbox in channels.** Newsletters, receipts and notifications each land in a channel of their own, like #newsletters. Make your own, put a few conversations in it, and similar mail follows. It’s off until you set it up, and sorting uses [Roder](https://roder.sh) with your own AI account.
- **Decide what gets your attention.** Snooze a thread until you have the answer, mute a busy conversation or set quiet hours for individual accounts.
- **Write now, send later.** Format a reply, schedule delivery and check the Outbox for anything that needs another try.

[![RumoMail in light mode, with three Gmail accounts, shared labels and a hiring conversation open](docs/screenshots/theme/light-on-bright-inbox.png)](docs/screenshots/theme/light-on-bright-inbox.png)

On Mac, [reply from a notification, check the widget or copy a sign-in code](docs/GUIDE.md#notifications-codes-widget) without switching away from what you’re doing.

## Use it with Gmail

1. Download the `.dmg`, open it and drag **RumoMail** into **Applications**.
2. Turn on 2-Step Verification in your Google Account and [create an app password](https://myaccount.google.com/apppasswords) for RumoMail.
3. Open RumoMail, choose **Add Account** and enter your Gmail address and the app password. Keep your regular Google password private.

Some work and school accounts [restrict app passwords](https://support.google.com/accounts/answer/185833). Check [compatibility and limitations](#limitations) before switching.

### With the Gmail API and your own OAuth client

If you prefer browser sign-in or need Gmail filters and vacation replies, [set up your own Google Cloud project](docs/GUIDE.md#with-the-gmail-api-and-your-own-oauth-client). RumoMail doesn’t ship with Google credentials.

### Try it without a Google account

Quit RumoMail first, then run this in Terminal to explore three sample inboxes. Demo mail lives separately from your accounts and resets each time.

```sh
open /Applications/RumoMail.app --args --demo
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

RumoMail connects directly to Gmail, stores your app password in macOS Keychain and keeps a searchable copy of synced mail on your Mac. Remote images load by default and can tell senders when you open a message. Turn off **Load remote images** in **Settings → Reading** to block them.

**AI is optional.** [Roder](https://roder.sh) powers summaries, draft replies and the [Canvas daily briefing](docs/GUIDE.md#the-canvas). These features can send mail content to your chosen model provider. Canvas can change mail and run shell commands without asking each time. Review [how Canvas works](docs/CANVAS.md) before enabling it. The separate [MCP server](docs/GUIDE.md#agents-mcp) is off by default.

**An account is optional too.** Sign in under **Settings → Sync** on each computer and your mail accounts, settings, labels and channels are the same on all of them. Your mail and passwords are never synced: each computer asks for the password of a mail account once.

## Limitations

- **Gmail compatibility.** Sign-in, sync, sending and search have automated coverage against local test servers. We haven’t verified those flows with a live Gmail account for 0.2.1.
- **Scheduled mail.** Keep RumoMail running and online for on-time delivery. If the app is closed, scheduled sends and snoozed threads wait until it opens again.

[Full compatibility notes](docs/GUIDE.md#limitations) · [Report a problem](https://github.com/PandelisZ/rumomail/issues)

## Build

RumoMail uses [Rust](https://www.rust-lang.org/), [GPUI](https://github.com/zed-industries/gpui) and SQLite. On macOS, install Rust with [rustup](https://rustup.rs/) and the Xcode command line tools. Run the following from the repository root.

```sh
cargo run --release -p rumomail-app -- --demo
```

Run `cargo test --workspace` for the test suite or `scripts/bundle.sh` to create `dist/RumoMail.app`. The source build targets macOS 13 and later. [Windows x64 build instructions](docs/BUILD.md#windows-x64) are also available.

[Build guide](docs/BUILD.md) · [Architecture](ARCHITECTURE.md) · [Test results and benchmarks](docs/VERIFICATION.md) · [Website](https://rumomail.com/) (built from the rumomail-platform repository)

## Contributing

[Open an issue](https://github.com/PandelisZ/rumomail/issues) with the steps to reproduce a bug, your RumoMail version and your OS version. Please remove email addresses, message contents and sign-in codes from screenshots. For code changes, start with the [contributing guide](CONTRIBUTING.md).

Released under the [MIT licence](LICENSE).
