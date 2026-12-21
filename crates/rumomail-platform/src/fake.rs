//! Recording fakes of the platform traits, for end-to-end tests of the
//! integration pipeline (new mail -> code detected -> clipboard -> notch ->
//! notification) without a window server. They behave like the real things
//! where behaviour matters (change counts, replace-on-show, withdrawals).
//!
//! The fakes hold one-time codes in memory, as the real clipboard would;
//! their `Debug` output never prints clipboard content.

use parking_lot::Mutex;
use rumomail_core::error::{Error, Result};
use rumomail_core::ids::ThreadKey;
use rumomail_core::notify::{
    CodeNotification, MailNotification, NoteNotification, NotificationAuthorization,
};
use rumomail_core::platform::{
    AppearanceSource, Clipboard, ClipboardToken, NotchPresenter, NotchRequest, Notifier,
    PrintDocument, Printer, SystemAppearance, WidgetSnapshot, WidgetWriter,
};
use rumomail_core::time::Timestamp;
use std::fmt;

// ---------------------------------------------------------------------------
// Clipboard
// ---------------------------------------------------------------------------

/// What a [`FakeClipboard`] holds.
#[derive(Clone, PartialEq, Eq)]
pub struct ClipboardContent {
    pub text: String,
    /// Written with the concealed + transient markers.
    pub concealed: bool,
}

impl fmt::Debug for ClipboardContent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClipboardContent")
            .field("text", &"<redacted>")
            .field("concealed", &self.concealed)
            .finish()
    }
}

#[derive(Default)]
struct ClipboardState {
    content: Option<ClipboardContent>,
    change_count: i64,
    writes: usize,
    clears: usize,
    fail_next: bool,
    /// The armed watchdog: the watched copy and its deadline.
    watch: Option<(ClipboardToken, Timestamp)>,
    arms: usize,
    disarms: usize,
}

/// An in-memory clipboard with `NSPasteboard`'s change-count semantics.
#[derive(Default)]
pub struct FakeClipboard {
    state: Mutex<ClipboardState>,
}

impl FakeClipboard {
    pub fn new() -> Self {
        Self::default()
    }

    /// Current content, if any.
    pub fn content(&self) -> Option<ClipboardContent> {
        self.state.lock().content.clone()
    }

    /// Current text, if any.
    pub fn text(&self) -> Option<String> {
        self.state.lock().content.as_ref().map(|c| c.text.clone())
    }

    /// Whether the current content was written concealed.
    pub fn is_concealed(&self) -> bool {
        self.state
            .lock()
            .content
            .as_ref()
            .is_some_and(|c| c.concealed)
    }

    /// Number of successful copies so far.
    pub fn write_count(&self) -> usize {
        self.state.lock().writes
    }

    /// Number of times `clear_if_unchanged` actually cleared.
    pub fn clear_count(&self) -> usize {
        self.state.lock().clears
    }

    /// The watchdog armed right now: the watched copy and its deadline.
    pub fn watchdog(&self) -> Option<(ClipboardToken, Timestamp)> {
        self.state.lock().watch
    }

    /// How often `arm_watchdog` succeeded.
    pub fn arm_count(&self) -> usize {
        self.state.lock().arms
    }

    /// How often `disarm_watchdog` was called (directly or through
    /// `clear_on_exit`).
    pub fn disarm_count(&self) -> usize {
        self.state.lock().disarms
    }

    /// What the real watchdog does when the app dies: clear the watched
    /// copy if it is still on the clipboard. Returns whether it cleared.
    pub fn simulate_app_death(&self) -> bool {
        let mut state = self.state.lock();
        match state.watch.take() {
            Some((token, _)) if state.change_count == token.0 => {
                state.change_count += 1;
                state.clears += 1;
                state.content = None;
                true
            }
            _ => false,
        }
    }

    /// Simulate the user (or another app) copying something.
    pub fn user_copies(&self, text: &str) {
        let mut state = self.state.lock();
        state.change_count += 1;
        state.content = Some(ClipboardContent {
            text: text.to_owned(),
            concealed: false,
        });
    }

    /// Make the next copy fail.
    pub fn fail_next_write(&self) {
        self.state.lock().fail_next = true;
    }

    fn write(&self, text: &str, concealed: bool) -> Result<ClipboardToken> {
        let mut state = self.state.lock();
        if std::mem::take(&mut state.fail_next) {
            return Err(Error::Io("fake clipboard failure".into()));
        }
        state.change_count += 1;
        state.writes += 1;
        state.content = Some(ClipboardContent {
            text: text.to_owned(),
            concealed,
        });
        Ok(ClipboardToken(state.change_count))
    }
}

impl fmt::Debug for FakeClipboard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.state.lock();
        f.debug_struct("FakeClipboard")
            .field("content", &state.content)
            .field("change_count", &state.change_count)
            .finish()
    }
}

impl Clipboard for FakeClipboard {
    fn copy_concealed(&self, text: &str) -> Result<ClipboardToken> {
        self.write(text, true)
    }

    fn copy_text(&self, text: &str) -> Result<ClipboardToken> {
        self.write(text, false)
    }

    fn clear_if_unchanged(&self, token: ClipboardToken) -> Result<bool> {
        let mut state = self.state.lock();
        if state.change_count != token.0 {
            return Ok(false);
        }
        state.change_count += 1;
        state.clears += 1;
        state.content = None;
        Ok(true)
    }

    fn arm_watchdog(&self, token: ClipboardToken, clear_at: Timestamp) -> Result<()> {
        let mut state = self.state.lock();
        let watchable =
            state.change_count == token.0 && state.content.as_ref().is_some_and(|c| c.concealed);
        if !watchable {
            return Err(Error::Invalid(
                "the clipboard watchdog can only watch the latest concealed copy".into(),
            ));
        }
        state.watch = Some((token, clear_at));
        state.arms += 1;
        Ok(())
    }

    fn disarm_watchdog(&self) {
        let mut state = self.state.lock();
        state.watch = None;
        state.disarms += 1;
    }
}

// ---------------------------------------------------------------------------
// Notch
// ---------------------------------------------------------------------------

#[derive(Default)]
struct NotchState {
    shown: Vec<NotchRequest>,
    visible: Option<NotchRequest>,
    dismissals: usize,
}

/// Records notch requests; the most recent one is "visible" until dismissed.
#[derive(Default)]
pub struct FakeNotch {
    state: Mutex<NotchState>,
}

impl FakeNotch {
    pub fn new() -> Self {
        Self::default()
    }
    /// Every request shown so far, oldest first.
    pub fn shown(&self) -> Vec<NotchRequest> {
        self.state.lock().shown.clone()
    }
    /// The popup currently on screen.
    pub fn visible(&self) -> Option<NotchRequest> {
        self.state.lock().visible.clone()
    }
    pub fn dismiss_count(&self) -> usize {
        self.state.lock().dismissals
    }
}

impl NotchPresenter for FakeNotch {
    fn show(&self, request: &NotchRequest) -> Result<()> {
        let mut state = self.state.lock();
        state.shown.push(request.clone());
        state.visible = Some(request.clone());
        Ok(())
    }

    fn dismiss(&self) {
        let mut state = self.state.lock();
        if state.visible.take().is_some() {
            state.dismissals += 1;
        }
    }
}

// ---------------------------------------------------------------------------
// Notifier
// ---------------------------------------------------------------------------

/// One thing a [`FakeNotifier`] was asked to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NotifierCall {
    RequestAuthorization,
    Mail(MailNotification),
    /// (`CodeNotification`'s `Debug` redacts the code.)
    Code(CodeNotification),
    Note(NoteNotification),
    Withdraw(ThreadKey),
    Badge(u32),
}

struct NotifierState {
    authorization: NotificationAuthorization,
    grant_on_request: bool,
    calls: Vec<NotifierCall>,
    /// Notifications currently in the (fake) notification centre.
    delivered: Vec<(ThreadKey, String)>,
    badge: u32,
}

/// Records notifications; keeps a list of "delivered" ones that
/// `withdraw_thread` removes, like the notification centre.
pub struct FakeNotifier {
    state: Mutex<NotifierState>,
}

impl Default for FakeNotifier {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeNotifier {
    /// An authorised notifier.
    pub fn new() -> Self {
        Self::with_authorization(NotificationAuthorization::Authorized)
    }

    pub fn with_authorization(authorization: NotificationAuthorization) -> Self {
        Self {
            state: Mutex::new(NotifierState {
                authorization,
                grant_on_request: true,
                calls: Vec::new(),
                delivered: Vec::new(),
                badge: 0,
            }),
        }
    }

    /// What `request_authorization` leads to when the state is
    /// `NotDetermined` (default: the user allows).
    pub fn set_grant_on_request(&self, grant: bool) {
        self.state.lock().grant_on_request = grant;
    }

    pub fn calls(&self) -> Vec<NotifierCall> {
        self.state.lock().calls.clone()
    }

    pub fn mail(&self) -> Vec<MailNotification> {
        self.state
            .lock()
            .calls
            .iter()
            .filter_map(|c| match c {
                NotifierCall::Mail(n) => Some(n.clone()),
                _ => None,
            })
            .collect()
    }

    pub fn codes(&self) -> Vec<CodeNotification> {
        self.state
            .lock()
            .calls
            .iter()
            .filter_map(|c| match c {
                NotifierCall::Code(n) => Some(n.clone()),
                _ => None,
            })
            .collect()
    }

    /// Request identifiers of notifications still in the notification
    /// centre.
    pub fn delivered(&self) -> Vec<String> {
        self.state
            .lock()
            .delivered
            .iter()
            .map(|(_, id)| id.clone())
            .collect()
    }

    pub fn badge(&self) -> u32 {
        self.state.lock().badge
    }
}

impl Notifier for FakeNotifier {
    fn authorization(&self) -> NotificationAuthorization {
        self.state.lock().authorization
    }

    fn request_authorization(&self) {
        let mut state = self.state.lock();
        state.calls.push(NotifierCall::RequestAuthorization);
        if state.authorization == NotificationAuthorization::NotDetermined {
            state.authorization = if state.grant_on_request {
                NotificationAuthorization::Authorized
            } else {
                NotificationAuthorization::Denied
            };
        }
    }

    fn post_mail(&self, notification: &MailNotification) -> Result<()> {
        let mut state = self.state.lock();
        ensure_can_post(state.authorization)?;
        state.calls.push(NotifierCall::Mail(notification.clone()));
        let id = notification.request_identifier();
        // Re-posting replaces.
        state.delivered.retain(|(_, existing)| *existing != id);
        state.delivered.push((notification.thread_key(), id));
        Ok(())
    }

    fn post_note(&self, note: &NoteNotification) -> Result<()> {
        let mut state = self.state.lock();
        ensure_can_post(state.authorization)?;
        state.calls.push(NotifierCall::Note(note.clone()));
        Ok(())
    }

    fn post_code(&self, notification: &CodeNotification) -> Result<()> {
        let mut state = self.state.lock();
        ensure_can_post(state.authorization)?;
        state.calls.push(NotifierCall::Code(notification.clone()));
        let key = ThreadKey::new(notification.account_id, notification.thread_id.clone());
        let id = crate::notifications::code_request_identifier(notification);
        state.delivered.retain(|(_, existing)| *existing != id);
        state.delivered.push((key, id));
        Ok(())
    }

    fn withdraw_thread(&self, thread: &ThreadKey) {
        let mut state = self.state.lock();
        state.calls.push(NotifierCall::Withdraw(thread.clone()));
        state.delivered.retain(|(key, _)| key != thread);
    }

    fn set_badge(&self, unread: u32) {
        let mut state = self.state.lock();
        state.calls.push(NotifierCall::Badge(unread));
        state.badge = unread;
    }
}

fn ensure_can_post(authorization: NotificationAuthorization) -> Result<()> {
    match authorization {
        NotificationAuthorization::Authorized | NotificationAuthorization::Provisional => Ok(()),
        other => Err(Error::Io(format!(
            "notifications are not authorised ({other:?})"
        ))),
    }
}

// ---------------------------------------------------------------------------
// Widget
// ---------------------------------------------------------------------------

/// Records widget snapshots.
#[derive(Default)]
pub struct FakeWidgetWriter {
    snapshots: Mutex<Vec<WidgetSnapshot>>,
}

impl FakeWidgetWriter {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn snapshots(&self) -> Vec<WidgetSnapshot> {
        self.snapshots.lock().clone()
    }
    pub fn last(&self) -> Option<WidgetSnapshot> {
        self.snapshots.lock().last().cloned()
    }
    /// The JSON the widget extension would read for the last snapshot.
    pub fn last_json(&self) -> Option<String> {
        self.last().and_then(|s| serde_json::to_string(&s).ok())
    }
}

impl WidgetWriter for FakeWidgetWriter {
    fn write(&self, snapshot: &WidgetSnapshot) -> Result<()> {
        self.snapshots.lock().push(snapshot.clone());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumomail_core::ids::{AccountId, MessageId, ThreadId};
    use rumomail_core::otp::OneTimeCode;
    use rumomail_core::platform::NotchContent;

    #[test]
    fn clipboard_change_count_semantics() {
        let clip = FakeClipboard::new();
        assert_eq!(clip.content(), None);
        let token = clip.copy_concealed("493817").unwrap();
        assert!(clip.is_concealed());
        assert_eq!(clip.text().as_deref(), Some("493817"));
        // The user copies something else: the code's token is stale.
        clip.user_copies("mine");
        assert!(!clip.clear_if_unchanged(token).unwrap());
        assert_eq!(clip.text().as_deref(), Some("mine"));
        assert!(!clip.is_concealed());
        // A fresh write can be cleared once.
        let token = clip.copy_text("link").unwrap();
        assert!(clip.clear_if_unchanged(token).unwrap());
        assert!(!clip.clear_if_unchanged(token).unwrap());
        assert_eq!(clip.content(), None);
        assert_eq!((clip.write_count(), clip.clear_count()), (2, 1));
        // Failure injection.
        clip.fail_next_write();
        assert!(clip.copy_concealed("1").is_err());
        assert!(clip.copy_concealed("1").is_ok());
        // Debug never shows content.
        assert!(!format!("{clip:?}").contains('1'), "{clip:?}");
    }

    fn notch_request(code: &str) -> NotchRequest {
        NotchRequest {
            content: NotchContent::OneTimeCode {
                code: OneTimeCode {
                    code: code.into(),
                    display: code.into(),
                    service: Some("GitHub".into()),
                    confidence: 95,
                },
                copied: true,
            },
            account_label: "Work".into(),
            account_color: "#4a86e8".into(),
            thread: ThreadKey::new(AccountId(1), "t1"),
            message_id: MessageId::new("m1"),
            duration_ms: 6000,
        }
    }

    #[test]
    fn notch_replaces_and_dismisses() {
        let notch = FakeNotch::new();
        notch.dismiss();
        assert_eq!(notch.dismiss_count(), 0);
        notch.show(&notch_request("111111")).unwrap();
        notch.show(&notch_request("222222")).unwrap();
        assert_eq!(notch.shown().len(), 2);
        assert_eq!(notch.visible(), Some(notch_request("222222")));
        notch.dismiss();
        assert_eq!(notch.visible(), None);
        assert_eq!(notch.dismiss_count(), 1);
    }

    fn mail(message: &str, thread: &str) -> MailNotification {
        MailNotification {
            account_id: AccountId(1),
            account_label: "Work".into(),
            thread_id: ThreadId::new(thread),
            message_id: MessageId::new(message),
            sender: "Grace".into(),
            subject: "Lunch?".into(),
            snippet: "Are you free".into(),
            sound: true,
        }
    }

    #[test]
    fn notifier_records_and_withdraws() {
        let notifier = FakeNotifier::new();
        notifier.post_mail(&mail("m1", "t1")).unwrap();
        notifier.post_mail(&mail("m2", "t1")).unwrap();
        notifier.post_mail(&mail("m3", "t2")).unwrap();
        notifier.post_mail(&mail("m3", "t2")).unwrap(); // replaces
        assert_eq!(notifier.delivered().len(), 3);
        notifier
            .post_code(&CodeNotification {
                account_id: AccountId(1),
                account_label: "Work".into(),
                thread_id: ThreadId::new("t9"),
                message_id: MessageId::new("m9"),
                service: "GitHub".into(),
                code: None,
                copied: true,
            })
            .unwrap();
        assert_eq!(notifier.codes().len(), 1);
        notifier.withdraw_thread(&ThreadKey::new(AccountId(1), "t1"));
        assert_eq!(notifier.delivered(), vec!["mail/1/m3", "code/1/m9"]);
        notifier.set_badge(7);
        assert_eq!(notifier.badge(), 7);
        assert_eq!(notifier.mail().len(), 4);
    }

    #[test]
    fn notifier_authorization_flow() {
        let notifier = FakeNotifier::with_authorization(NotificationAuthorization::NotDetermined);
        assert!(notifier.post_mail(&mail("m1", "t1")).is_err());
        notifier.request_authorization();
        assert_eq!(
            notifier.authorization(),
            NotificationAuthorization::Authorized
        );
        assert!(notifier.post_mail(&mail("m1", "t1")).is_ok());

        let denied = FakeNotifier::with_authorization(NotificationAuthorization::NotDetermined);
        denied.set_grant_on_request(false);
        denied.request_authorization();
        assert_eq!(denied.authorization(), NotificationAuthorization::Denied);
        assert!(denied.post_mail(&mail("m1", "t1")).is_err());
        assert!(denied.mail().is_empty());

        let unavailable = FakeNotifier::with_authorization(NotificationAuthorization::Unavailable);
        unavailable.request_authorization();
        assert_eq!(
            unavailable.authorization(),
            NotificationAuthorization::Unavailable
        );
    }

    #[test]
    fn widget_writer_records() {
        let writer = FakeWidgetWriter::new();
        assert_eq!(writer.last(), None);
        let snapshot = WidgetSnapshot {
            version: 1,
            generated_at: rumomail_core::Timestamp(1),
            total_unread: 2,
            accounts: Vec::new(),
            compose_url: "rumomail://compose".into(),
        };
        writer.write(&snapshot).unwrap();
        assert_eq!(writer.last(), Some(snapshot));
        assert!(writer.last_json().unwrap().contains("\"total_unread\":2"));
    }
}

// ---------------------------------------------------------------------------
// Printer
// ---------------------------------------------------------------------------

/// Records the documents handed to it instead of showing a print panel.
#[derive(Default)]
pub struct FakePrinter {
    printed: Mutex<Vec<PrintDocument>>,
    fail_next: Mutex<bool>,
}

impl FakePrinter {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn printed(&self) -> Vec<PrintDocument> {
        self.printed.lock().clone()
    }
    pub fn last(&self) -> Option<PrintDocument> {
        self.printed.lock().last().cloned()
    }
    /// Make the next `print` fail (no printer, panel could not open).
    pub fn fail_next(&self) {
        *self.fail_next.lock() = true;
    }
}

impl Printer for FakePrinter {
    fn print(&self, document: &PrintDocument) -> Result<()> {
        if std::mem::take(&mut *self.fail_next.lock()) {
            return Err(Error::Io("printing failed (injected)".into()));
        }
        if document.messages.is_empty() {
            return Err(Error::Invalid("there is nothing to print".into()));
        }
        self.printed.lock().push(document.clone());
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// System appearance
// ---------------------------------------------------------------------------

/// A settable [`AppearanceSource`]. `set` only stores the value; a test that
/// wants the app to react publishes `PlatformEvent::AppearanceChanged`
/// itself, as the real source does.
#[derive(Default)]
pub struct FakeAppearance {
    current: Mutex<SystemAppearance>,
}

impl FakeAppearance {
    pub fn new(appearance: SystemAppearance) -> Self {
        Self {
            current: Mutex::new(appearance),
        }
    }
    pub fn set(&self, appearance: SystemAppearance) {
        *self.current.lock() = appearance;
    }
}

impl AppearanceSource for FakeAppearance {
    fn appearance(&self) -> SystemAppearance {
        self.current.lock().clone()
    }
}
