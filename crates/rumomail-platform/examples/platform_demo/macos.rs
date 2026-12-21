//! Visual check of the macOS integration, without the rest of RumoMail.
//!
//! ```text
//! cargo run -p rumomail-platform --example platform_demo -- [options]
//!
//!   --seconds <n>         how long to run before quitting (default 9)
//!   --hold-ms <n>         how long the popup stays (default 6000)
//!   --mail                show a new-mail popup instead of a one-time code
//!   --pill                force the non-notch fallback (pill under the menu bar)
//!   --both                show the code popup, then the new-mail popup
//!   --private-clipboard   copy to a private pasteboard instead of the real clipboard
//!   --clear-after <n>     auto-clear the clipboard after n seconds (default 20)
//!   --no-notification     do not post OS notifications
//!   --badge <n>           set the Dock badge (only visible when bundled)
//!   --widget              write a sample widget snapshot and ask for a reload
//!   --widget-out <path>   write the sample snapshot to this file instead
//!   --regular             run as a regular (Dock) app like RumoMail, not an accessory
//!   --watchdog            arm the clipboard watchdog and the termination handling:
//!                         `kill -9` or `kill -TERM` the demo and the code is cleared
//!   --print-pdf <path>    write a sample conversation to a PDF (no panel)
//! ```
//!
//! While the popup is up the demo prints `focus:` lines: whether this
//! process is active, has a key window, is the frontmost app, and what the
//! panel's window properties are. Start it with another app in front to see
//! that the popup leaves keyboard focus where it was.
//!
//! What it does: detects the code in a fake verification mail with the real
//! extractor, copies it (concealed) to the clipboard, shows the notch popup,
//! posts a one-time-code and a new-mail notification, and prints every
//! platform event. The code itself is never printed.
//!
//! Notifications need an app bundle: run `crates/rumomail-platform/demo-bundle.sh`
//! to wrap this example in an ad-hoc signed `.app` and launch it. Under plain
//! `cargo run` the notifier reports `Unavailable`; the popup and the
//! clipboard work either way.

use dispatch2::{DispatchQueue, DispatchTime};
use objc2::MainThreadMarker;
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
use rumomail_core::event::EventBus;
use rumomail_core::ids::{AccountId, MessageId, ThreadId, ThreadKey};
use rumomail_core::model::{Account, Address, ThreadSummary};
use rumomail_core::notify::{CodeNotification, MailNotification, NotificationAuthorization};
use rumomail_core::otp::{OneTimeCodeScanner, OtpInput};
use rumomail_core::platform::{
    Clipboard, NotchContent, NotchPresenter, NotchRequest, Notifier, PlatformEvent, WidgetWriter,
};
use rumomail_core::time::Timestamp;
use rumomail_platform::clipboard::{Pasteboard, auto_clear};
use rumomail_platform::notch::{NotchPanel, Placement, panel_facts};
use rumomail_platform::notifications::UserNotifier;
use rumomail_platform::otp::Extractor;
use rumomail_platform::widget::{AccountFeed, SnapshotWriter, build_snapshot};
use std::sync::Arc;
use std::time::Duration;

struct Options {
    seconds: u64,
    hold_ms: u64,
    mail: bool,
    both: bool,
    pill: bool,
    private_clipboard: bool,
    clear_after: u64,
    notifications: bool,
    badge: Option<u32>,
    widget: bool,
    widget_out: Option<String>,
    regular: bool,
    watchdog: bool,
    print_pdf: Option<String>,
}

fn options() -> Options {
    let mut o = Options {
        seconds: 9,
        hold_ms: 6000,
        mail: false,
        both: false,
        pill: false,
        private_clipboard: false,
        clear_after: 20,
        notifications: true,
        badge: None,
        widget: false,
        widget_out: None,
        regular: false,
        watchdog: false,
        print_pdf: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut number = |name: &str| -> u64 {
            args.next()
                .and_then(|v| v.parse().ok())
                .unwrap_or_else(|| panic!("{name} needs a number"))
        };
        match arg.as_str() {
            "--seconds" => o.seconds = number("--seconds"),
            "--hold-ms" => o.hold_ms = number("--hold-ms"),
            "--clear-after" => o.clear_after = number("--clear-after"),
            "--badge" => o.badge = Some(number("--badge") as u32),
            "--mail" => o.mail = true,
            "--both" => o.both = true,
            "--pill" => o.pill = true,
            "--private-clipboard" => o.private_clipboard = true,
            "--no-notification" => o.notifications = false,
            "--widget" => o.widget = true,
            "--widget-out" => o.widget_out = args.next(),
            "--regular" => o.regular = true,
            "--watchdog" => o.watchdog = true,
            "--print-pdf" => o.print_pdf = args.next(),
            // macOS passes -psn_… or -NS… arguments to bundled apps.
            other if other.starts_with('-') && !other.starts_with("--") => {}
            other => panic!("unknown option {other}"),
        }
    }
    o
}

const ACCOUNT: AccountId = AccountId(1);

pub fn main() {
    let options = options();
    let mtm = MainThreadMarker::new().expect("the demo starts on the main thread");
    let app = NSApplication::sharedApplication(mtm);
    // No Dock icon, no menu bar takeover, and never frontmost.
    app.setActivationPolicy(if options.badge.is_some() || options.regular {
        NSApplicationActivationPolicy::Regular
    } else {
        NSApplicationActivationPolicy::Accessory
    });

    let events: Arc<EventBus<PlatformEvent>> = Arc::new(EventBus::new());
    let rx = events.subscribe();
    std::thread::spawn(move || {
        while let Ok(event) = rx.recv_blocking() {
            // `PlatformEvent`'s Debug never prints a code.
            println!("event: {event:?}");
        }
    });

    // ---- 1. A fake verification mail, through the real extractor ---------
    let extractor = Extractor::new();
    let mail = OtpInput {
        from_name: Some("GitHub"),
        from_email: "noreply@github.com",
        subject: "[GitHub] Please verify your device",
        plain: Some(
            "Hey octocat!\n\nA sign in attempt requires further verification.\n\n\
             Verification code: 493817\n\nIf you did not attempt to sign in, change your password.",
        ),
        html_text: None,
        snippet: "",
    };
    let started = std::time::Instant::now();
    let code = extractor.detect(&mail).expect("the demo mail has a code");
    println!(
        "detected: {code:?} in {:?} (the code itself is never printed)",
        started.elapsed()
    );

    // ---- 2. Clipboard (concealed) -----------------------------------------
    let pasteboard = if options.private_clipboard {
        Pasteboard::private()
    } else {
        Pasteboard::general()
    };
    let clipboard: Arc<dyn Clipboard> = Arc::new(pasteboard.clone());
    let token = clipboard.copy_concealed(&code.code).expect("copy");
    println!(
        "clipboard: copied concealed (change count {}), types: {:?}",
        token.0,
        pasteboard.types()
    );
    if let Some(name) = pasteboard.name() {
        // A pasteboard name is not a secret; it lets another process look
        // at what this demo wrote.
        println!("clipboard: private pasteboard {name}");
    }
    if options.watchdog {
        // What the app does for every copied code: a detached helper that
        // clears it if this process dies, and a handler for SIGTERM/SIGINT.
        let clear_at = Timestamp::now().plus(Duration::from_secs(options.clear_after.max(1)));
        let armed = clipboard.arm_watchdog(token, clear_at);
        println!(
            "watchdog: armed -> {armed:?}, helper {:?}, pid {:?}",
            pasteboard.watchdog_helper().map(|h| h.program),
            pasteboard.watchdog_pid()
        );
        match rumomail_platform::signals::install(events.clone()) {
            Ok(termination) => {
                termination.guard_clipboard(clipboard.clone(), token);
                println!("signals: installed (pid {})", std::process::id());
            }
            Err(error) => println!("signals: {error}"),
        }
    }
    if options.clear_after > 0 {
        auto_clear(
            clipboard.clone(),
            token,
            Duration::from_secs(options.clear_after),
            Some(events.clone()),
        );
    }

    // ---- 3. Notch popup ----------------------------------------------------
    let thread = ThreadKey::new(ACCOUNT, "18c2f0");
    let placement = if options.pill {
        Placement::ForcePill
    } else {
        Placement::Auto
    };
    let notch = NotchPanel::new(events.clone())
        .with_clipboard(clipboard.clone())
        .with_placement(placement);
    let code_request = NotchRequest {
        content: NotchContent::OneTimeCode {
            code: code.clone(),
            copied: true,
        },
        account_label: "Work".into(),
        account_color: "#4a86e8".into(),
        thread: thread.clone(),
        message_id: MessageId::new("18c2f1"),
        duration_ms: options.hold_ms,
    };
    let mail_request = NotchRequest {
        content: NotchContent::NewMail {
            sender: "Grace Hopper".into(),
            subject: "Lunch on Thursday?".into(),
            snippet: "Are you free at noon? I booked a table at the place on Alder Street.".into(),
        },
        account_label: "Personal".into(),
        account_color: "#e8710a".into(),
        thread: ThreadKey::new(AccountId(2), "18c300"),
        message_id: MessageId::new("18c301"),
        duration_ms: options.hold_ms,
    };
    if options.mail {
        notch.show(&mail_request).expect("show");
    } else {
        notch.show(&code_request).expect("show");
    }
    // Focus report: before the popup is on screen, while it is up, and after
    // it closed. `frontmost` is the system's frontmost application.
    let focus_report = move |when: &'static str| {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let app = NSApplication::sharedApplication(mtm);
        let frontmost = objc2_app_kit::NSWorkspace::sharedWorkspace()
            .frontmostApplication()
            .map(|a| {
                (
                    a.processIdentifier(),
                    a.localizedName().map(|n| n.to_string()).unwrap_or_default(),
                )
            });
        println!(
            "focus ({when}): own pid {}, app active={}, has key window={}, frontmost={frontmost:?}, panel={:?}",
            std::process::id(),
            app.isActive(),
            app.keyWindow().is_some(),
            panel_facts(mtm)
        );
    };
    focus_report("before");
    for (when, at_ms) in [
        ("during", options.hold_ms / 2),
        ("after", options.hold_ms + 1200),
    ] {
        let _ = DispatchQueue::main().after(
            DispatchTime::try_from(Duration::from_millis(at_ms)).unwrap_or(DispatchTime::NOW),
            move || focus_report(when),
        );
    }
    if options.both {
        let notch = notch.clone();
        let request = mail_request.clone();
        let _ = DispatchQueue::main().after(
            DispatchTime::try_from(Duration::from_millis(options.hold_ms / 2))
                .unwrap_or(DispatchTime::NOW),
            move || {
                let _ = notch.show(&request);
            },
        );
    }
    for (i, screen) in rumomail_platform::notch::screen_metrics(mtm)
        .iter()
        .enumerate()
    {
        println!(
            "screen {i}: {}x{} built-in={} notch={:?} menu bar={}",
            screen.frame.width,
            screen.frame.height,
            screen.built_in,
            screen.notch(),
            screen.menu_bar_height()
        );
    }

    // ---- 4. Notifications ---------------------------------------------------
    let notifier = UserNotifier::new(events.clone());
    println!(
        "notifications: available={} authorization={:?}",
        notifier.is_available(),
        notifier.authorization()
    );
    if let Some(badge) = options.badge {
        notifier.set_badge(badge);
    }
    if options.notifications && notifier.is_available() {
        notifier.request_authorization();
        let notifier = notifier.clone();
        let thread = thread.clone();
        // Give the permission prompt / settings read a moment.
        std::thread::spawn(move || {
            for _ in 0..40 {
                if notifier.authorization() != NotificationAuthorization::NotDetermined {
                    break;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            println!(
                "notifications: authorization now {:?}",
                notifier.authorization()
            );
            let posted_code = notifier.post_code(&CodeNotification {
                account_id: ACCOUNT,
                account_label: "Work".into(),
                thread_id: thread.thread_id.clone(),
                message_id: MessageId::new("18c2f1"),
                service: "GitHub".into(),
                code: None,
                copied: true,
            });
            println!("notifications: post_code -> {posted_code:?}");
            let posted_mail = notifier.post_mail(&MailNotification {
                account_id: AccountId(2),
                account_label: "Personal".into(),
                thread_id: ThreadId::new("18c300"),
                message_id: MessageId::new("18c301"),
                sender: "Grace Hopper".into(),
                subject: "Lunch on Thursday?".into(),
                snippet: "Are you free at noon? I booked a table.".into(),
                sound: false,
            });
            println!("notifications: post_mail -> {posted_mail:?}");
        });
    }

    // ---- 5. Widget snapshot (optional) --------------------------------------
    if let Some(path) = &options.widget_out {
        let writer = SnapshotWriter::new(path);
        let result = writer.write(&sample_snapshot());
        println!("widget: wrote {} -> {result:?}", writer.path().display());
    } else if options.widget {
        // Sample data goes where the widget reads, but never over a real
        // account's snapshot.
        match SnapshotWriter::for_demo() {
            Ok(Some(writer)) => {
                let result = writer.write(&sample_snapshot());
                println!("widget: wrote {} -> {result:?}", writer.path().display());
            }
            Ok(None) => println!("widget: a real snapshot is in place; sample data not written"),
            Err(error) => println!("widget: {error}"),
        }
    }

    // ---- 6. Print to PDF (optional) -----------------------------------------
    if let Some(path) = &options.print_pdf {
        use rumomail_core::model::{BodyBlock, RenderedBody, TextSpan};
        use rumomail_core::platform::{PrintDocument, PrintMessage};
        let document = PrintDocument {
            title: "Lunch on Thursday?".into(),
            account: "ada@example.com".into(),
            messages: vec![PrintMessage {
                from: "Grace Hopper <grace@example.com>".into(),
                recipients: vec!["To: Ada Lovelace <ada@example.com>".into()],
                date: "19 Dec 2026, 10:04".into(),
                body: RenderedBody {
                    blocks: vec![
                        BodyBlock::Paragraph {
                            spans: vec![
                                TextSpan::plain("Are you free at noon? I booked a table at "),
                                TextSpan {
                                    text: "the place on Alder Street".into(),
                                    link: Some("https://example.com/alder".into()),
                                    ..TextSpan::default()
                                },
                                TextSpan::plain("."),
                            ],
                        },
                        BodyBlock::Quote {
                            depth: 1,
                            spans: vec![TextSpan::plain("Shall we have lunch this week?")],
                        },
                    ],
                    blocked_remote_images: 1,
                },
                attachments: vec!["menu.pdf (84 KB)".into()],
            }],
        };
        let result = rumomail_platform::print::AppKitPrinter::new()
            .write_pdf(&document, std::path::Path::new(path));
        println!("print: wrote {path} -> {result:?}");
    }

    // ---- quit ---------------------------------------------------------------
    let _ = DispatchQueue::main().after(
        DispatchTime::try_from(Duration::from_secs(options.seconds)).unwrap_or(DispatchTime::NOW),
        move || {
            // Do not leave the fake code on the clipboard when the demo
            // quits before the auto-clear fires.
            let cleared = pasteboard.clear_if_unchanged(token);
            println!("clipboard: cleared on exit -> {cleared:?}");
            pasteboard_cleanup(&pasteboard, options.private_clipboard);
            std::process::exit(0);
        },
    );
    app.run();
}

fn pasteboard_cleanup(pasteboard: &Pasteboard, private: bool) {
    if private {
        pasteboard.release();
    }
}

fn sample_snapshot() -> rumomail_core::platform::WidgetSnapshot {
    let account = |id: i64, email: &str, alias: &str, color: &str| Account {
        connection: Default::default(),
        id: AccountId(id),
        email: email.into(),
        display_name: "Ada Lovelace".into(),
        position: (id - 1) as u32,
        color_index: 0,
        alias: Some(alias.into()),
        color: Some(color.into()),
        notify: Default::default(),
        signature: String::new(),
        authenticated: true,
        created_at: Timestamp(0),
    };
    let now = Timestamp::now();
    let thread = |account: i64,
                  id: &str,
                  from: (&str, &str),
                  subject: &str,
                  snippet: &str,
                  age_min: u64,
                  unread: bool| {
        ThreadSummary {
            local: Default::default(),
            key: ThreadKey::new(AccountId(account), id),
            subject: subject.into(),
            snippet: snippet.into(),
            participants: vec![Address::new(from.0, from.1)],
            last_date: now.minus(Duration::from_secs(age_min * 60)),
            message_count: 1,
            unread,
            starred: false,
            important: false,
            has_attachments: false,
            has_draft: false,
            label_ids: Vec::new(),
        }
    };
    let work = account(1, "ada@example.com", "Work", "#4a86e8");
    let personal = account(2, "ada@home.example", "Personal", "#e8710a");
    let work_threads = [
        thread(
            1,
            "w1",
            ("Grace Hopper", "grace@example.com"),
            "Q3 planning doc",
            "I left comments on the roadmap section, mostly about the sync engine.",
            4,
            true,
        ),
        thread(
            1,
            "w2",
            ("GitHub", "noreply@github.com"),
            "[GitHub] Please verify your device",
            "Verification code: 493817",
            9,
            true,
        ),
        thread(
            1,
            "w3",
            ("Linus Torvalds", "linus@example.com"),
            "Re: patch series v4",
            "Applied, thanks. One nit on the error path in patch 3.",
            55,
            false,
        ),
        thread(
            1,
            "w4",
            ("CI", "builds@ci.example"),
            "Build #20418 passed",
            "All 412 tests passed in 3m 12s.",
            130,
            false,
        ),
    ];
    let personal_threads = [
        thread(
            2,
            "p1",
            ("Mum", "mum@example.net"),
            "Sunday lunch",
            "Are you coming on Sunday? Dad is making the roast.",
            20,
            true,
        ),
        thread(
            2,
            "p2",
            ("Alpine Ski House", "stay@alpineskihouse.com"),
            "Your booking is confirmed",
            "We look forward to welcoming you on March 20.",
            300,
            false,
        ),
    ];
    build_snapshot(
        &[
            AccountFeed {
                account: &work,
                unread: 12,
                threads: &work_threads,
                code_threads: &[],
            },
            AccountFeed {
                account: &personal,
                unread: 3,
                threads: &personal_threads,
                code_threads: &[],
            },
        ],
        now,
    )
}
