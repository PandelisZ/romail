//! macOS integration contracts: the notch popup, the clipboard, the notifier,
//! the widget snapshot, and the events the integration pipeline emits.
//!
//! `rumomail-platform` implements the traits with AppKit / UserNotifications /
//! WidgetKit. The pipeline that connects sync events to them (in
//! `rumomail-app`) is written against the traits, so the end-to-end path
//! "new mail -> code detected -> clipboard -> notch -> notification" runs in
//! tests with recording fakes and no window server.
//!
//! Threading: trait methods may be called from any thread; implementations
//! hop to the main thread themselves where AppKit requires it and must not
//! block the caller on it for long.

use crate::deeplink::DeepLink;
use crate::error::Result;
use crate::ids::{AccountId, MessageId, ThreadId, ThreadKey};
use crate::notify::{
    CodeNotification, MailNotification, NoteNotification, NotificationAuthorization,
    NotificationResponse,
};
use crate::otp::OneTimeCode;
use crate::time::Timestamp;
use serde::{Deserialize, Serialize};

/// The app's bundle identifier.
pub const BUNDLE_ID: &str = "com.rumomail.app";
/// The bundle identifier of Romail 0.2.x, before the rename to RumoMail.
/// Read only to migrate what macOS keeps per bundle identifier (the
/// preferences domain, see `rumomail_platform::migrate`) and the Keychain
/// items it stored ([`crate::config::LEGACY_KEYCHAIN_SERVICE`], the same
/// string, kept as a stored-data identifier).
pub const LEGACY_BUNDLE_ID: &str = "sh.roder.romail";
/// Bundle identifier of the WidgetKit extension embedded in `RumoMail.app`.
pub const WIDGET_BUNDLE_ID: &str = "com.rumomail.app.widget";
/// WidgetKit `kind` of the RumoMail widget (reload target).
pub const WIDGET_KIND: &str = "RumoMailWidget";
/// File name of the widget snapshot inside the shared container.
pub const WIDGET_SNAPSHOT_FILE: &str = "widget-snapshot.json";
/// Bumped when [`WidgetSnapshot`]'s JSON shape changes incompatibly; the
/// Swift side shows a placeholder for versions it does not know.
pub const WIDGET_SNAPSHOT_VERSION: u32 = 1;

// ---------------------------------------------------------------------------
// Notch popup
// ---------------------------------------------------------------------------

/// `[notch]` in `config.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotchConfig {
    /// Show the popup at all (one-time codes; new mail if
    /// `NotificationConfig::notch_for_new_mail`).
    pub enabled: bool,
    /// How long it stays before sliding back, in milliseconds.
    pub duration_ms: u64,
}

impl Default for NotchConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            duration_ms: 6000,
        }
    }
}

/// What the notch popup shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NotchContent {
    /// Icon + service name + the code in large monospaced digits, with a
    /// "Copied" confirmation when `copied`. (`OneTimeCode`'s `Debug` redacts
    /// the code.)
    OneTimeCode { code: OneTimeCode, copied: bool },
    /// A new-mail summary. Untrusted text, shown as plain text.
    NewMail {
        sender: String,
        subject: String,
        snippet: String,
    },
}

/// A request to show the notch popup (or, on displays without a notch, the
/// pill under the menu bar at top centre). Showing a new one replaces the
/// current one. The panel never takes keyboard focus.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotchRequest {
    pub content: NotchContent,
    /// Account alias (or address) shown as a caption.
    pub account_label: String,
    /// Account colour, `#rrggbb`.
    pub account_color: String,
    /// The thread a click opens.
    pub thread: ThreadKey,
    pub message_id: MessageId,
    /// Auto-dismiss delay.
    pub duration_ms: u64,
}

/// What the user did with the popup.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NotchInteraction {
    /// Clicked the code: copy it again.
    CopyAgain,
    /// Clicked the popup body: open the message.
    Open,
    /// It timed out or was swiped/clicked away.
    Dismissed,
}

/// Shows notch popups. Implemented by `rumomail-platform` (an `NSPanel`).
pub trait NotchPresenter: Send + Sync {
    fn show(&self, request: &NotchRequest) -> Result<()>;
    /// Hide the current popup, if any.
    fn dismiss(&self);
}

// ---------------------------------------------------------------------------
// Clipboard
// ---------------------------------------------------------------------------

/// Identifies one write to the pasteboard (`NSPasteboard.changeCount` right
/// after the write), so a later auto-clear only clears what RumoMail put there.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ClipboardToken(pub i64);

/// The system clipboard.
pub trait Clipboard: Send + Sync {
    /// Put `text` on the general pasteboard **marked as a secret**: besides
    /// the string type the item carries `org.nspasteboard.ConcealedType` and
    /// `org.nspasteboard.TransientType`, so clipboard managers skip it.
    fn copy_concealed(&self, text: &str) -> Result<ClipboardToken>;

    /// Ordinary copy (links, addresses).
    fn copy_text(&self, text: &str) -> Result<ClipboardToken>;

    /// Clear the pasteboard iff nothing has been copied since `token`.
    /// Returns whether it was cleared.
    fn clear_if_unchanged(&self, token: ClipboardToken) -> Result<bool>;

    /// Hand the concealed copy identified by `token` to the **clipboard
    /// watchdog**, so the code is cleared at `clear_at` even if the app has
    /// been killed or has crashed by then (see [`ClipboardWatch`]). Called
    /// right after `copy_concealed`; replaces the watch of an earlier copy.
    /// The in-process timer (`clear_if_unchanged`) stays the normal path;
    /// when it clears first, the watchdog finds nothing to do.
    ///
    /// The default is for fakes and for running outside the app bundle
    /// where no helper can be spawned: nothing is armed.
    fn arm_watchdog(&self, token: ClipboardToken, clear_at: Timestamp) -> Result<()> {
        let _ = (token, clear_at);
        Ok(())
    }

    /// Stop watching (the code was cleared in-process, or the user copied
    /// something else). Idempotent.
    fn disarm_watchdog(&self) {}

    /// Clear `token`'s copy **now** if it is still on the pasteboard, and
    /// disarm the watchdog. Called from the termination path (SIGTERM,
    /// SIGINT, normal quit): must be quick and must not need the main run
    /// loop.
    fn clear_on_exit(&self, token: ClipboardToken) -> Result<bool> {
        self.disarm_watchdog();
        self.clear_if_unchanged(token)
    }
}

/// What the clipboard watchdog is told. It is a tiny detached helper
/// process (the app's own binary started with [`CLIPBOARD_WATCHDOG_FLAG`],
/// in its own session so it survives the app) that receives exactly one
/// line of JSON of this type on **stdin** and then:
///
/// 1. sleeps until `clear_at`, waking early when the process `parent_pid`
///    no longer exists (polled; about once a second) or when stdin reports
///    a `disarm` line / EOF **after** a disarm;
/// 2. clears the general pasteboard **only if** its `changeCount` still
///    equals `change_count` *and* the SHA-256 of its current string equals
///    `content_sha256` (so something the user copied meanwhile is never
///    touched, even if another app reset the counter);
/// 3. exits. It never outlives `clear_at` by more than a second.
///
/// The code itself is never given to the watchdog: not in argv, not in the
/// environment, not on stdin. Only this digest is, and a one-time code's
/// digest is useless after the code expired. Nothing is logged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardWatch {
    /// The app's pid; the watchdog acts as soon as it is gone.
    pub parent_pid: u32,
    /// `NSPasteboard.changeCount` right after the concealed copy.
    pub change_count: i64,
    /// Lower-case hex SHA-256 of the copied string.
    pub content_sha256: String,
    /// Clear no later than this (the copy's `auto_clear_secs` deadline).
    pub clear_at: Timestamp,
}

/// Hidden command-line flag that makes the `rumomail` binary run as the
/// clipboard watchdog instead of starting the app (handled first thing in
/// `main`, before any window, config or database is touched).
pub const CLIPBOARD_WATCHDOG_FLAG: &str = "--clipboard-watchdog";
/// The line that disarms a running watchdog (written to its stdin).
pub const CLIPBOARD_WATCHDOG_DISARM: &str = "disarm";

/// What the watchdog does at one poll. Pure, so the decision table is
/// tested here and the helper itself is a few lines of pasteboard calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WatchdogStep {
    /// Keep waiting.
    Wait,
    /// Clear the pasteboard (subject to the content check) and exit.
    ClearAndExit,
    /// Exit without touching the pasteboard.
    Exit,
}

impl ClipboardWatch {
    /// Decide the next step from what the helper observes.
    ///
    /// * the pasteboard no longer holds our copy -> exit, hands off;
    /// * disarmed while the app is alive -> exit;
    /// * the app is gone, or the deadline passed -> clear and exit
    ///   (a disarm cannot be trusted once the parent is dead: a crashing
    ///   app closes the pipe exactly like a disarming one does not).
    pub fn step(
        &self,
        now: Timestamp,
        parent_alive: bool,
        disarmed: bool,
        current_change_count: i64,
    ) -> WatchdogStep {
        if current_change_count != self.change_count {
            return WatchdogStep::Exit;
        }
        if disarmed && parent_alive {
            return WatchdogStep::Exit;
        }
        if !parent_alive || now >= self.clear_at {
            return WatchdogStep::ClearAndExit;
        }
        WatchdogStep::Wait
    }
}

// ---------------------------------------------------------------------------
// System appearance (theme inputs)
// ---------------------------------------------------------------------------

/// What the theme needs to know about the system, read by `rumomail-platform`
/// (`NSApp.effectiveAppearance`, `NSColor.controlAccentColor`,
/// `NSWorkspace.accessibilityDisplayShouldReduceTransparency` /
/// `…ShouldIncreaseContrast` / `…ShouldReduceMotion`) and re-read when the
/// system posts a change ([`PlatformEvent::AppearanceChanged`]).
///
/// The theme (`rumomail-app/src/theme.rs`) is a pure function of this plus
/// `UiConfig`; views use theme tokens only.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SystemAppearance {
    pub dark: bool,
    /// The user's accent colour as `#rrggbb`; `None` when it cannot be read
    /// (tests, non-bundle runs): the theme then uses its own neutral accent.
    pub accent: Option<String>,
    /// "Reduce transparency": the theme switches every glass surface to its
    /// solid fallback and the window is opened opaque.
    pub reduce_transparency: bool,
    /// "Increase contrast": stronger borders, no low-contrast text tokens.
    pub increase_contrast: bool,
    /// "Reduce motion": transitions are replaced by cross-fades or nothing.
    pub reduce_motion: bool,
}

impl Default for SystemAppearance {
    fn default() -> Self {
        Self {
            dark: true,
            accent: None,
            reduce_transparency: false,
            increase_contrast: false,
            reduce_motion: false,
        }
    }
}

impl SystemAppearance {
    /// Whether the window should be translucent, after the user's override
    /// (`UiConfig::translucency`).
    pub fn translucent(&self, override_: Option<bool>) -> bool {
        override_.unwrap_or(!self.reduce_transparency)
    }
    /// Whether the high-contrast variant applies (`UiConfig::high_contrast`).
    pub fn high_contrast(&self, override_: Option<bool>) -> bool {
        override_.unwrap_or(self.increase_contrast)
    }
}

/// Reads the system appearance. Implemented by `rumomail-platform`; the fake
/// returns a settable value.
pub trait AppearanceSource: Send + Sync {
    /// Current values. Cheap (cached; refreshed on the system notification).
    fn appearance(&self) -> SystemAppearance;
}

// ---------------------------------------------------------------------------
// Printing
// ---------------------------------------------------------------------------

/// One message of a [`PrintDocument`]. All text is untrusted e-mail text,
/// already reduced to display-safe blocks by `MailService::render_body`;
/// the printer lays it out as text and never loads anything remote.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrintMessage {
    /// "Ada Lovelace <ada@example.com>".
    pub from: String,
    /// "To: …" / "Cc: …" lines, already formatted.
    pub recipients: Vec<String>,
    /// Formatted local date and time.
    pub date: String,
    pub body: crate::model::RenderedBody,
    /// Attachment names with sizes ("plan.pdf (120 KB)"); listed, not
    /// embedded.
    pub attachments: Vec<String>,
}

/// A conversation prepared for printing / "Save as PDF" (`cmd-shift-p`). Built by
/// the reader from the thread it shows (expanded messages only, or all).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrintDocument {
    /// The subject; also the print job's name and the PDF's default file
    /// name (the printer sanitises it for the file system).
    pub title: String,
    /// The account the mail belongs to (header line).
    pub account: String,
    pub messages: Vec<PrintMessage>,
}

/// Prints through AppKit: builds an attributed string in an off-screen
/// text view and runs `NSPrintOperation` with the standard print panel
/// (which provides "Save as PDF"). Implemented by `rumomail-platform`; hops to
/// the main thread itself and returns once the panel has been shown.
pub trait Printer: Send + Sync {
    fn print(&self, document: &PrintDocument) -> Result<()>;
}

// ---------------------------------------------------------------------------
// OS notifications and the Dock badge
// ---------------------------------------------------------------------------

/// Posts notifications through `UNUserNotificationCenter`. Responses come
/// back as [`PlatformEvent::NotificationActivated`].
pub trait Notifier: Send + Sync {
    /// Current permission state. Cheap (cached; refreshed asynchronously).
    fn authorization(&self) -> NotificationAuthorization;

    /// Ask the user for permission if not yet determined. Non-blocking; the
    /// result shows up in `authorization()` and as
    /// [`PlatformEvent::AuthorizationChanged`].
    fn request_authorization(&self);

    fn post_mail(&self, notification: &MailNotification) -> Result<()>;

    fn post_code(&self, notification: &CodeNotification) -> Result<()>;

    /// Post one of RumoMail's own notes (not about a message).
    fn post_note(&self, note: &NoteNotification) -> Result<()> {
        let _ = note;
        Err(crate::error::Error::unimplemented("Notifier::post_note"))
    }

    /// Remove delivered notifications of a thread (it was read, archived or
    /// trashed elsewhere).
    fn withdraw_thread(&self, thread: &ThreadKey);

    /// Set the Dock badge (0 clears it).
    fn set_badge(&self, unread: u32);
}

// ---------------------------------------------------------------------------
// Widget snapshot
// ---------------------------------------------------------------------------

/// One thread row in the widget. Untrusted e-mail text, plain text only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WidgetThread {
    pub thread_id: ThreadId,
    pub sender: String,
    pub subject: String,
    /// Must have any one-time code removed (and is empty for messages in
    /// which a code was detected).
    pub snippet: String,
    /// Unix milliseconds.
    pub date: Timestamp,
    pub unread: bool,
    /// `rumomail://thread/...` link opened when the row is tapped.
    pub url: String,
}

/// One account in the widget.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WidgetAccount {
    pub id: AccountId,
    pub email: String,
    /// Alias, or the address when no alias is set.
    pub label: String,
    /// `#rrggbb`.
    pub color: String,
    /// Unread threads in the Inbox.
    pub unread: u32,
    /// Newest Inbox threads, newest first (at most
    /// [`WidgetSnapshot::MAX_THREADS_PER_ACCOUNT`]).
    pub threads: Vec<WidgetThread>,
}

/// Everything the WidgetKit extension shows, written by the app as compact
/// JSON (snake_case keys; shape pinned by a test in this module) to
/// [`WIDGET_SNAPSHOT_FILE`] in the shared container. The extension only
/// reads this file; it has no network, database or Keychain access.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WidgetSnapshot {
    pub version: u32,
    pub generated_at: Timestamp,
    /// Sum of the accounts' unread counts.
    pub total_unread: u32,
    pub accounts: Vec<WidgetAccount>,
    /// `rumomail://compose` link for the widget's compose button.
    pub compose_url: String,
}

impl WidgetSnapshot {
    pub const MAX_THREADS_PER_ACCOUNT: usize = 8;

    /// Whether two snapshots would render the same (ignores
    /// `generated_at`); used to skip rewriting the file and reloading
    /// timelines when nothing visible changed.
    pub fn same_content(&self, other: &WidgetSnapshot) -> bool {
        self.version == other.version
            && self.total_unread == other.total_unread
            && self.accounts == other.accounts
            && self.compose_url == other.compose_url
    }
}

/// Writes the snapshot where the widget can read it and asks WidgetKit to
/// reload timelines. Implemented by `rumomail-platform`.
pub trait WidgetWriter: Send + Sync {
    /// Atomically replace the snapshot file and request a timeline reload.
    fn write(&self, snapshot: &WidgetSnapshot) -> Result<()>;
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

/// Things that happened at the platform boundary. Emitted by
/// `rumomail-platform` (user responses, incoming links) and by the app's
/// integration pipeline (what it did), on one `EventBus<PlatformEvent>`.
/// The app reacts to the first kind; tests observe the second.
///
/// No variant carries a code in a form that `Debug` would print.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlatformEvent {
    /// Dark/light, accent colour or an accessibility display setting
    /// changed; the app rebuilds its theme from the new values.
    AppearanceChanged {
        appearance: SystemAppearance,
    },
    /// The Mac woke from sleep or the network path changed; the app forwards
    /// it as `MailService::note_activity`.
    SystemActivity {
        activity: crate::syncpolicy::ActivityEvent,
    },
    /// The process was asked to terminate (SIGTERM / SIGINT / quit). The
    /// platform crate has already run `Clipboard::clear_on_exit` for an
    /// outstanding code; the app flushes what it must and exits.
    Terminating,
    /// A one-time code was detected in newly arrived mail and passed the
    /// `OtpConfig::should_act` gate.
    CodeDetected {
        account_id: AccountId,
        thread_id: ThreadId,
        message_id: MessageId,
        service: Option<String>,
        confidence: u8,
    },
    /// The code of `message_id` was put on the clipboard (concealed).
    CodeCopied {
        message_id: MessageId,
    },
    /// The auto-clear timer ran; `cleared` is false if the user had copied
    /// something else in the meantime.
    ClipboardAutoClear {
        cleared: bool,
    },
    /// The notch popup was shown.
    NotchShown {
        request: NotchRequest,
    },
    /// The user interacted with the notch popup (or it timed out).
    NotchInteracted {
        interaction: NotchInteraction,
        thread: ThreadKey,
        message_id: MessageId,
    },
    /// A new-mail notification was handed to the notification centre.
    MailNotificationPosted {
        account_id: AccountId,
        message_id: MessageId,
    },
    /// A one-time-code notification was handed to the notification centre.
    CodeNotificationPosted {
        account_id: AccountId,
        message_id: MessageId,
    },
    /// The user clicked a notification or one of its buttons.
    NotificationActivated {
        response: NotificationResponse,
    },
    AuthorizationChanged {
        authorization: NotificationAuthorization,
    },
    BadgeChanged {
        unread: u32,
    },
    /// The widget snapshot was rewritten.
    WidgetSnapshotWritten {
        total_unread: u32,
    },
    /// macOS asked the app to open a `rumomail://` URL (widget tap, another
    /// app, the command line). Already parsed and validated.
    DeepLinkOpened {
        link: DeepLink,
    },
}

#[cfg(test)]
mod watchdog_tests {
    use super::*;

    #[test]
    fn watchdog_decisions() {
        let watch = ClipboardWatch {
            parent_pid: 4242,
            change_count: 17,
            content_sha256: "ab".repeat(32),
            clear_at: Timestamp(10_000),
        };
        use WatchdogStep::*;
        // (now, parent alive, disarmed, change count) -> step
        for (now, alive, disarmed, count, want) in [
            (1_000, true, false, 17, Wait),
            (10_000, true, false, 17, ClearAndExit),
            (1_000, false, false, 17, ClearAndExit), // app killed or crashed
            (1_000, true, true, 17, Exit),           // cleared in-process
            (1_000, false, true, 17, ClearAndExit),  // died right after a disarm line
            (1_000, true, false, 18, Exit),          // the user copied something else
            (20_000, false, false, 18, Exit),
        ] {
            assert_eq!(
                watch.step(Timestamp(now), alive, disarmed, count),
                want,
                "now={now} alive={alive} disarmed={disarmed} count={count}"
            );
        }
        // The request carries a digest, never the code.
        let json = serde_json::to_string(&watch).unwrap();
        assert_eq!(
            serde_json::from_str::<ClipboardWatch>(&json).unwrap(),
            watch
        );
        assert!(json.contains("content_sha256"));
    }

    #[test]
    fn appearance_overrides() {
        let mut a = SystemAppearance::default();
        assert!(a.translucent(None) && !a.high_contrast(None));
        a.reduce_transparency = true;
        a.increase_contrast = true;
        assert!(!a.translucent(None) && a.high_contrast(None));
        assert!(a.translucent(Some(true)) && !a.high_contrast(Some(false)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot() -> WidgetSnapshot {
        WidgetSnapshot {
            version: WIDGET_SNAPSHOT_VERSION,
            generated_at: Timestamp(1_700_000_000_000),
            total_unread: 3,
            accounts: vec![WidgetAccount {
                id: AccountId(1),
                email: "ada@example.com".into(),
                label: "Work".into(),
                color: "#4a86e8".into(),
                unread: 3,
                threads: vec![WidgetThread {
                    thread_id: ThreadId::new("18c2"),
                    sender: "Grace".into(),
                    subject: "Lunch?".into(),
                    snippet: "Are you free".into(),
                    date: Timestamp(1_699_999_000_000),
                    unread: true,
                    url: "rumomail://thread/ada%40example.com/18c2".into(),
                }],
            }],
            compose_url: "rumomail://compose".into(),
        }
    }

    /// The Swift extension decodes exactly this; change both sides together
    /// and bump `WIDGET_SNAPSHOT_VERSION` if a change is incompatible.
    #[test]
    fn widget_snapshot_json_shape_is_pinned() {
        let json = serde_json::to_string(&snapshot()).unwrap();
        assert_eq!(
            json,
            concat!(
                r#"{"version":1,"generated_at":1700000000000,"total_unread":3,"accounts":["#,
                r##"{"id":1,"email":"ada@example.com","label":"Work","color":"#4a86e8","unread":3,"##,
                r#""threads":[{"thread_id":"18c2","sender":"Grace","subject":"Lunch?","#,
                r#""snippet":"Are you free","date":1699999000000,"unread":true,"#,
                r#""url":"rumomail://thread/ada%40example.com/18c2"}]}],"#,
                r#""compose_url":"rumomail://compose"}"#
            )
        );
        assert_eq!(
            serde_json::from_str::<WidgetSnapshot>(&json).unwrap(),
            snapshot()
        );
    }

    #[test]
    fn same_content_ignores_the_timestamp() {
        let a = snapshot();
        let mut b = snapshot();
        b.generated_at = Timestamp(5);
        assert!(a.same_content(&b));
        b.accounts[0].threads[0].unread = false;
        assert!(!a.same_content(&b));
    }

    #[test]
    fn notch_and_events_do_not_print_codes() {
        let request = NotchRequest {
            content: NotchContent::OneTimeCode {
                code: OneTimeCode {
                    code: "493817".into(),
                    display: "493 817".into(),
                    service: Some("GitHub".into()),
                    confidence: 96,
                },
                copied: true,
            },
            account_label: "Work".into(),
            account_color: "#4a86e8".into(),
            thread: ThreadKey::new(AccountId(1), "t"),
            message_id: MessageId::new("m"),
            duration_ms: NotchConfig::default().duration_ms,
        };
        let event = PlatformEvent::NotchShown { request };
        let dbg = format!("{event:?}");
        assert!(!dbg.contains("493") && !dbg.contains("817"), "{dbg}");
        assert!(dbg.contains("GitHub"));
    }

    #[test]
    fn identifiers_are_consistent() {
        assert!(WIDGET_BUNDLE_ID.starts_with(BUNDLE_ID));
        // The Keychain service kept the 0.2.x bundle identifier when the
        // app was renamed (existing items stay findable).
        assert_eq!(LEGACY_BUNDLE_ID, crate::config::LEGACY_KEYCHAIN_SERVICE);
        assert_ne!(BUNDLE_ID, LEGACY_BUNDLE_ID);
        assert!(NotchConfig::default().enabled);
    }
}
