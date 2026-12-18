//! macOS integration contracts: the notch popup, the clipboard, the notifier,
//! the widget snapshot, and the events the integration pipeline emits.
//!
//! `romail-platform` implements the traits with AppKit / UserNotifications /
//! WidgetKit. The pipeline that connects sync events to them (in
//! `romail-app`) is written against the traits, so the end-to-end path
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
    CodeNotification, MailNotification, NotificationAuthorization, NotificationResponse,
};
use crate::otp::OneTimeCode;
use crate::time::Timestamp;
use serde::{Deserialize, Serialize};

/// The app's bundle identifier (also the Keychain service name).
pub const BUNDLE_ID: &str = "sh.roder.romail";
/// Bundle identifier of the WidgetKit extension embedded in `Romail.app`.
pub const WIDGET_BUNDLE_ID: &str = "sh.roder.romail.widget";
/// WidgetKit `kind` of the Romail widget (reload target).
pub const WIDGET_KIND: &str = "RomailWidget";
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

/// Shows notch popups. Implemented by `romail-platform` (an `NSPanel`).
pub trait NotchPresenter: Send + Sync {
    fn show(&self, request: &NotchRequest) -> Result<()>;
    /// Hide the current popup, if any.
    fn dismiss(&self);
}

// ---------------------------------------------------------------------------
// Clipboard
// ---------------------------------------------------------------------------

/// Identifies one write to the pasteboard (`NSPasteboard.changeCount` right
/// after the write), so a later auto-clear only clears what Romail put there.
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
    /// `romail://thread/...` link opened when the row is tapped.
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
    /// `romail://compose` link for the widget's compose button.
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
/// reload timelines. Implemented by `romail-platform`.
pub trait WidgetWriter: Send + Sync {
    /// Atomically replace the snapshot file and request a timeline reload.
    fn write(&self, snapshot: &WidgetSnapshot) -> Result<()>;
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

/// Things that happened at the platform boundary. Emitted by
/// `romail-platform` (user responses, incoming links) and by the app's
/// integration pipeline (what it did), on one `EventBus<PlatformEvent>`.
/// The app reacts to the first kind; tests observe the second.
///
/// No variant carries a code in a form that `Debug` would print.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlatformEvent {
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
    /// macOS asked the app to open a `romail://` URL (widget tap, another
    /// app, the command line). Already parsed and validated.
    DeepLinkOpened {
        link: DeepLink,
    },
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
                    url: "romail://thread/ada%40example.com/18c2".into(),
                }],
            }],
            compose_url: "romail://compose".into(),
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
                r#""url":"romail://thread/ada%40example.com/18c2"}]}],"#,
                r#""compose_url":"romail://compose"}"#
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
        assert_eq!(BUNDLE_ID, crate::config::KEYCHAIN_SERVICE);
        assert!(NotchConfig::default().enabled);
    }
}
