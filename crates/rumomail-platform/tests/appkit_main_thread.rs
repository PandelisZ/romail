//! Checks that need the process's real main thread and a window server:
//! the notch panel (level, non-activation, keyboard focus stays with the
//! frontmost app), printing to PDF, and the system observers.
//!
//! libtest runs tests on worker threads, where AppKit refuses to work, so
//! this target has `harness = false` and its own `main`. It prints one line
//! per check in libtest's style and exits non-zero if any check failed.
//!
//! The notch check shows the real popup for about a second (with a made-up
//! code, on a private pasteboard). Without a display (a headless session)
//! the window checks are skipped, loudly.

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
    macos::main();
}

#[cfg(target_os = "macos")]
mod macos {
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject};
    use objc2::{MainThreadMarker, msg_send};
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSApplicationDidBecomeActiveNotification,
        NSApplicationDidResignActiveNotification, NSScreen, NSWorkspace,
        NSWorkspaceDidWakeNotification,
    };
    use objc2_foundation::{
        NSArray, NSBundle, NSDate, NSDictionary, NSNotificationCenter, NSNumber, NSRunLoop,
        NSString, NSURL,
    };
    use rumomail_core::event::EventBus;
    use rumomail_core::ids::{AccountId, MessageId, ThreadKey};
    use rumomail_core::model::{BodyBlock, RenderedBody, TextSpan};
    use rumomail_core::otp::OneTimeCode;
    use rumomail_core::platform::{
        AppearanceSource, Clipboard, NotchContent, NotchInteraction, NotchPresenter, NotchRequest,
        PlatformEvent, PrintDocument, PrintMessage,
    };
    use rumomail_core::syncpolicy::ActivityEvent;
    use rumomail_platform::activity::{ActivityObserver, ActivityOptions};
    use rumomail_platform::appearance::SystemAppearanceSource;
    use rumomail_platform::clipboard::Pasteboard;
    use rumomail_platform::notch::{NotchPanel, PANEL_LEVEL, panel_facts};
    use rumomail_platform::print::AppKitPrinter;
    use std::sync::Arc;
    use std::time::Duration;

    type Check = fn(MainThreadMarker) -> Result<(), String>;

    macro_rules! ensure {
        ($cond:expr, $($arg:tt)*) => {
            if !$cond {
                return Err(format!($($arg)*));
            }
        };
    }

    /// Let the main run loop (and with it the main dispatch queue) run.
    fn pump(duration: Duration) {
        let until = NSDate::dateWithTimeIntervalSinceNow(duration.as_secs_f64());
        NSRunLoop::mainRunLoop().runUntilDate(&until);
    }

    fn frontmost_pid() -> Option<i32> {
        NSWorkspace::sharedWorkspace()
            .frontmostApplication()
            .map(|app| app.processIdentifier())
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        /// Returns a +1 retained CFArray of CFDictionary.
        fn CGWindowListCopyWindowInfo(option: u32, relative_to: u32) -> *mut AnyObject;
    }

    /// The window-server layer of every on-screen window of this process.
    /// This is what the window server reports, independent of what AppKit
    /// believes.
    fn own_window_layers() -> Vec<i64> {
        const ON_SCREEN_ONLY: u32 = 1;
        // SAFETY: the function returns a retained CFArray (toll-free bridged
        // to NSArray) or null.
        let list: Option<Retained<NSArray<NSDictionary<NSString, AnyObject>>>> =
            unsafe { Retained::from_raw(CGWindowListCopyWindowInfo(ON_SCREEN_ONLY, 0).cast()) };
        let me = i64::from(std::process::id());
        let number = |entry: &NSDictionary<NSString, AnyObject>, key: &str| {
            entry
                .objectForKey(&NSString::from_str(key))
                .and_then(|value| value.downcast::<NSNumber>().ok())
                .map(|n| n.as_i64())
        };
        list.map(|list| {
            list.iter()
                .filter(|entry| number(entry, "kCGWindowOwnerPID") == Some(me))
                .filter_map(|entry| number(&entry, "kCGWindowLayer"))
                .collect()
        })
        .unwrap_or_default()
    }

    // -----------------------------------------------------------------------
    // Notch panel
    // -----------------------------------------------------------------------

    fn notch_panel_floats_above_the_menu_bar_and_never_takes_focus(
        mtm: MainThreadMarker,
    ) -> Result<(), String> {
        if NSScreen::screens(mtm).is_empty() {
            println!("    (no display attached: window checks skipped)");
            return Ok(());
        }
        let app = NSApplication::sharedApplication(mtm);
        let me = std::process::id() as i32;
        let before = frontmost_pid();
        ensure!(
            before != Some(me),
            "the test process is frontmost before showing anything"
        );
        ensure!(
            panel_facts(mtm).is_none(),
            "a panel exists before the first popup"
        );

        let events = Arc::new(EventBus::new());
        let rx = events.subscribe();
        let pasteboard = Pasteboard::private();
        let clipboard: Arc<dyn Clipboard> = Arc::new(pasteboard.clone());
        let notch = NotchPanel::new(events.clone()).with_clipboard(clipboard);
        let request = NotchRequest {
            content: NotchContent::OneTimeCode {
                code: OneTimeCode {
                    code: "493817".into(),
                    display: "493 817".into(),
                    service: Some("Example".into()),
                    confidence: 90,
                },
                copied: true,
            },
            account_label: "Test".into(),
            account_color: "#8e8e93".into(),
            thread: ThreadKey::new(AccountId(1), "t1"),
            message_id: MessageId::new("m1"),
            duration_ms: 900,
        };
        notch.show(&request).map_err(|e| e.to_string())?;
        // Past the opening animation, before the auto-dismiss.
        pump(Duration::from_millis(550));

        let facts = panel_facts(mtm).ok_or("no panel after show")?;
        ensure!(facts.visible, "the panel is not visible: {facts:?}");
        ensure!(
            facts.level == PANEL_LEVEL,
            "level {} != {PANEL_LEVEL}",
            facts.level
        );
        ensure!(
            PANEL_LEVEL == 27,
            "PANEL_LEVEL is {PANEL_LEVEL}, expected main-menu level 24 + 3"
        );
        ensure!(
            facts.non_activating,
            "the panel is not a non-activating panel"
        );
        ensure!(facts.borderless, "the panel has a title bar");
        ensure!(!facts.can_become_key, "the panel can become key");
        ensure!(!facts.can_become_main, "the panel can become main");
        ensure!(
            !facts.is_key && !facts.is_main,
            "the panel is key or main: {facts:?}"
        );
        ensure!(
            !facts.hides_on_deactivate,
            "the panel hides when the app is inactive"
        );
        ensure!(facts.on_all_spaces, "the panel does not join all Spaces");
        ensure!(
            facts.frame.width > 100.0 && facts.frame.height > 20.0,
            "odd frame {:?}",
            facts.frame
        );

        // The window server agrees about the level.
        let layers = own_window_layers();
        ensure!(
            layers.contains(&(PANEL_LEVEL as i64)),
            "the window server lists our windows at layers {layers:?}, not {PANEL_LEVEL}"
        );

        // Focus: our process did not become active, has no key window, and
        // is not the frontmost app.
        ensure!(!app.isActive(), "showing the popup activated the app");
        ensure!(app.keyWindow().is_none(), "the app has a key window");
        let during = frontmost_pid();
        ensure!(during != Some(me), "the popup made this process frontmost");
        if during != before {
            // The user switched apps in this half second. Not our doing
            // (we are not frontmost, checked above), so not a failure.
            println!("    (the frontmost app changed during the check: {before:?} -> {during:?})");
        }

        // It dismisses itself (the shortest stay is 1.5 s, then the closing
        // animation) and reports it; focus is still elsewhere.
        pump(Duration::from_millis(1900));
        let facts = panel_facts(mtm).ok_or("panel gone")?;
        ensure!(
            !facts.visible,
            "the panel is still visible after its duration"
        );
        let mut dismissed = false;
        while let Ok(event) = rx.try_recv() {
            if let PlatformEvent::NotchInteracted { interaction, .. } = event {
                dismissed |= interaction == NotchInteraction::Dismissed;
            }
        }
        ensure!(dismissed, "no Dismissed event after the timeout");
        ensure!(!app.isActive(), "the app is active after the popup closed");
        ensure!(
            frontmost_pid() != Some(me),
            "this process is frontmost after the popup closed"
        );
        ensure!(
            !own_window_layers().contains(&(PANEL_LEVEL as i64)),
            "the panel is still on screen"
        );
        pasteboard.release();
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Printing
    // -----------------------------------------------------------------------

    fn long_document() -> PrintDocument {
        let paragraph = |i: usize| BodyBlock::Paragraph {
            spans: vec![
                TextSpan::plain(format!("Paragraph {i} of the quarterly plan. ")),
                TextSpan {
                    text: "A tracked link".into(),
                    link: Some("https://tracker.invalid/pixel?id=42".into()),
                    ..TextSpan::default()
                },
                TextSpan::plain(
                    " followed by enough ordinary words to wrap over more than one line \
                     of the printed page, so that pagination has something to do.",
                ),
            ],
        };
        let mut blocks = vec![BodyBlock::Heading {
            level: 1,
            spans: vec![TextSpan::plain("Zeppelin itinerary")],
        }];
        blocks.extend((1..=90).map(paragraph));
        blocks.push(BodyBlock::ImagePlaceholder {
            alt: "remote chart".into(),
        });
        blocks.push(BodyBlock::Preformatted {
            text: "let answer = 42;".into(),
        });
        PrintDocument {
            title: "Re: plans/2026: final".into(),
            account: "ada@example.com".into(),
            messages: vec![
                PrintMessage {
                    from: "Ada Lovelace <ada@example.com>".into(),
                    recipients: vec!["To: Charles Babbage <charles@example.com>".into()],
                    date: "19 Dec 2026, 10:04".into(),
                    body: RenderedBody {
                        blocks,
                        blocked_remote_images: 1,
                    },
                    attachments: vec!["engine.pdf (120 KB)".into()],
                },
                PrintMessage {
                    from: "Charles Babbage <charles@example.com>".into(),
                    recipients: vec!["To: Ada Lovelace <ada@example.com>".into()],
                    date: "19 Dec 2026, 11:30".into(),
                    body: RenderedBody {
                        blocks: vec![BodyBlock::Paragraph {
                            spans: vec![TextSpan::plain("Splendid, the Difference Engine agrees.")],
                        }],
                        blocked_remote_images: 0,
                    },
                    attachments: vec![],
                },
            ],
        }
    }

    /// Page count and text of a PDF, read back with PDFKit.
    fn read_pdf(path: &std::path::Path) -> Result<(usize, String), String> {
        let bundle = NSBundle::bundleWithPath(&NSString::from_str(
            "/System/Library/Frameworks/PDFKit.framework",
        ))
        .ok_or("PDFKit.framework not found")?;
        // SAFETY: loading a system framework.
        let loaded = unsafe { bundle.load() };
        ensure!(loaded, "could not load PDFKit");
        let class = AnyClass::get(c"PDFDocument").ok_or("no PDFDocument class")?;
        let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
        // SAFETY: `-[PDFDocument initWithURL:]` returns a retained document
        // or nil; `pageCount` is an NSUInteger; `string` an NSString or nil.
        unsafe {
            let allocated: objc2::rc::Allocated<AnyObject> = msg_send![class, alloc];
            let document: Option<Retained<AnyObject>> = msg_send![allocated, initWithURL: &*url];
            let document = document.ok_or("PDFKit could not open the file")?;
            let pages: usize = msg_send![&*document, pageCount];
            let text: Option<Retained<NSString>> = msg_send![&*document, string];
            Ok((pages, text.map(|t| t.to_string()).unwrap_or_default()))
        }
    }

    fn a_conversation_prints_to_a_paginated_pdf_without_loading_anything(
        _mtm: MainThreadMarker,
    ) -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let path = dir.path().join("conversation.pdf");
        AppKitPrinter::new()
            .write_pdf(&long_document(), &path)
            .map_err(|e| e.to_string())?;
        let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
        ensure!(
            bytes.starts_with(b"%PDF"),
            "not a PDF ({} bytes)",
            bytes.len()
        );
        // A text-only PDF of a few pages: nothing was embedded or fetched.
        ensure!(bytes.len() < 2_000_000, "the PDF is {} bytes", bytes.len());

        let (pages, text) = read_pdf(&path)?;
        ensure!(pages >= 3, "expected several pages, got {pages}");
        ensure!(pages < 40, "runaway pagination: {pages} pages");
        let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
        for needle in [
            "Re: plans/2026: final",
            "ada@example.com · 2 messages",
            "Ada Lovelace <ada@example.com>",
            "To: Charles Babbage <charles@example.com>",
            "Zeppelin itinerary",
            "Paragraph 1 of the quarterly plan.",
            "Paragraph 90 of the quarterly plan.",
            // The link target is on paper, as text.
            "A tracked link <https://tracker.invalid/pixel?id=42>",
            "[image not loaded: remote chart]",
            "let answer = 42;",
            "1 remote image was not loaded.",
            "Attachments: engine.pdf (120 KB)",
            "Splendid, the Difference Engine agrees.",
        ] {
            ensure!(flat.contains(needle), "the PDF text lacks {needle:?}");
        }

        // An empty conversation is refused rather than printed blank.
        let empty = PrintDocument {
            title: "t".into(),
            account: "a".into(),
            messages: vec![],
        };
        ensure!(
            AppKitPrinter::new()
                .write_pdf(&empty, &dir.path().join("empty.pdf"))
                .is_err(),
            "an empty document was printed"
        );
        ensure!(
            !dir.path().join("empty.pdf").exists(),
            "an empty PDF was written"
        );
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Observers
    // -----------------------------------------------------------------------

    fn drain(rx: &async_channel::Receiver<PlatformEvent>) -> Vec<ActivityEvent> {
        let mut out = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let PlatformEvent::SystemActivity { activity } = event {
                out.push(activity);
            }
        }
        out
    }

    fn wake_focus_and_network_observers_report_activity(
        _mtm: MainThreadMarker,
    ) -> Result<(), String> {
        let events = Arc::new(EventBus::new());
        let rx = events.subscribe();
        let observer = ActivityObserver::install(events.clone(), ActivityOptions::all());
        pump(Duration::from_millis(400));
        // The path monitor reported the current state, which is not a change.
        ensure!(
            observer.online().is_some(),
            "the network path monitor never reported"
        );
        ensure!(
            drain(&rx).is_empty(),
            "activity reported before anything happened"
        );

        let workspace = NSWorkspace::sharedWorkspace().notificationCenter();
        let default = NSNotificationCenter::defaultCenter();
        // SAFETY: posting notifications by their public names with no
        // object, exactly as the system does.
        unsafe {
            workspace.postNotificationName_object(NSWorkspaceDidWakeNotification, None);
            default.postNotificationName_object(NSApplicationDidBecomeActiveNotification, None);
            default.postNotificationName_object(NSApplicationDidResignActiveNotification, None);
        }
        pump(Duration::from_millis(200));
        let seen = drain(&rx);
        ensure!(
            seen == [
                ActivityEvent::Woke,
                ActivityEvent::Focused,
                ActivityEvent::Unfocused
            ],
            "unexpected activity {seen:?}"
        );
        ensure!(ActivityEvent::Woke.syncs_now(), "wake does not sync now");

        // Default options: focus is the shell's to report.
        drop(observer);
        let observer = ActivityObserver::install(events.clone(), ActivityOptions::default());
        // SAFETY: as above.
        unsafe {
            default.postNotificationName_object(NSApplicationDidBecomeActiveNotification, None);
            workspace.postNotificationName_object(NSWorkspaceDidWakeNotification, None);
        }
        pump(Duration::from_millis(200));
        let seen = drain(&rx);
        ensure!(
            seen == [ActivityEvent::Woke],
            "unexpected activity {seen:?}"
        );

        // Dropped: nothing is observed any more.
        drop(observer);
        // SAFETY: as above.
        unsafe {
            workspace.postNotificationName_object(NSWorkspaceDidWakeNotification, None);
        }
        pump(Duration::from_millis(200));
        ensure!(drain(&rx).is_empty(), "a dropped observer still reports");
        Ok(())
    }

    fn the_appearance_source_reads_the_system(_mtm: MainThreadMarker) -> Result<(), String> {
        let events = Arc::new(EventBus::new());
        let rx = events.subscribe();
        let source = SystemAppearanceSource::new(Some(events));
        let appearance = source.appearance();
        ensure!(
            appearance == rumomail_platform::appearance::read(),
            "cache differs from a fresh read"
        );
        let accent = appearance.accent.clone().ok_or("no accent colour")?;
        ensure!(
            accent.len() == 7 && accent.starts_with('#'),
            "odd accent {accent}"
        );
        // The window follows the accessibility setting unless overridden.
        ensure!(
            appearance.translucent(None) != appearance.reduce_transparency,
            "translucency does not follow Reduce Transparency"
        );
        ensure!(
            !source.refresh(),
            "refresh reported a change that did not happen"
        );
        pump(Duration::from_millis(100));
        ensure!(rx.try_recv().is_err(), "a change was published without one");
        Ok(())
    }

    pub fn main() {
        let Some(mtm) = MainThreadMarker::new() else {
            eprintln!("appkit_main_thread must run on the main thread");
            std::process::exit(2);
        };
        // An accessory app: no Dock icon, never activated by showing a
        // window. (RumoMail itself is a regular app; the popup's behaviour
        // does not depend on the policy, see PLATFORM.md.)
        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

        let filter: Option<String> = std::env::args().skip(1).find(|a| !a.starts_with('-'));
        let checks: &[(&str, Check)] = &[
            (
                "notch_panel_floats_above_the_menu_bar_and_never_takes_focus",
                notch_panel_floats_above_the_menu_bar_and_never_takes_focus,
            ),
            (
                "a_conversation_prints_to_a_paginated_pdf_without_loading_anything",
                a_conversation_prints_to_a_paginated_pdf_without_loading_anything,
            ),
            (
                "wake_focus_and_network_observers_report_activity",
                wake_focus_and_network_observers_report_activity,
            ),
            (
                "the_appearance_source_reads_the_system",
                the_appearance_source_reads_the_system,
            ),
        ];
        let selected: Vec<_> = checks
            .iter()
            .filter(|(name, _)| filter.as_deref().is_none_or(|f| name.contains(f)))
            .collect();
        println!("\nrunning {} tests", selected.len());
        let mut failed = 0;
        for (name, check) in &selected {
            match check(mtm) {
                Ok(()) => println!("test {name} ... ok"),
                Err(reason) => {
                    failed += 1;
                    println!("test {name} ... FAILED\n    {reason}");
                }
            }
        }
        println!(
            "\ntest result: {}. {} passed; {failed} failed; 0 ignored\n",
            if failed == 0 { "ok" } else { "FAILED" },
            selected.len() - failed
        );
        std::process::exit(i32::from(failed != 0));
    }
}
