//! New-mail notifications: rules, quiet hours, the notification payload and
//! the actions a notification can send back.
//!
//! `rumomail-platform` posts these through `UNUserNotificationCenter`; the
//! decision logic is here so it is testable without macOS.

use crate::ids::{AccountId, LabelId, MessageId, ThreadId, ThreadKey};
use crate::model::system_labels;
use crate::mutation::MailAction;
use serde::{Deserialize, Serialize};

/// Which new messages produce a notification. Set per account
/// (`Account::notify`) and optionally per label (`LabelPrefs::notify`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotifyRule {
    /// Every new unread message outside Spam/Trash, including mail that
    /// skips the Inbox.
    All,
    /// New mail in the Inbox.
    #[default]
    InboxOnly,
    /// New mail Gmail marked important.
    Important,
    /// Never.
    None,
}

impl NotifyRule {
    pub const ALL: [NotifyRule; 4] = [
        NotifyRule::All,
        NotifyRule::InboxOnly,
        NotifyRule::Important,
        NotifyRule::None,
    ];

    pub fn describe(self) -> &'static str {
        match self {
            NotifyRule::All => "All new mail",
            NotifyRule::InboxOnly => "Inbox only",
            NotifyRule::Important => "Important only",
            NotifyRule::None => "None",
        }
    }

    /// Whether a message with these labels satisfies the rule on its own.
    fn admits(self, labels: &[LabelId]) -> bool {
        let has = |id: &str| labels.iter().any(|l| l.as_str() == id);
        match self {
            NotifyRule::All => true,
            NotifyRule::InboxOnly => has(system_labels::INBOX),
            NotifyRule::Important => has(system_labels::IMPORTANT),
            NotifyRule::None => false,
        }
    }
}

/// A daily window in local time during which notifications are held back.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct QuietHours {
    pub enabled: bool,
    /// Minutes after local midnight, 0..1440.
    pub start_minute: u16,
    /// Minutes after local midnight, 0..1440. May be earlier than
    /// `start_minute` (the window then spans midnight). Equal to
    /// `start_minute` means the whole day.
    pub end_minute: u16,
}

impl Default for QuietHours {
    fn default() -> Self {
        Self {
            enabled: false,
            start_minute: 22 * 60,
            end_minute: 7 * 60,
        }
    }
}

impl QuietHours {
    /// Whether `minute_of_day` (local time, 0..1440) falls in the window.
    /// The start is inclusive, the end exclusive.
    pub fn contains(&self, minute_of_day: u16) -> bool {
        if !self.enabled {
            return false;
        }
        let (start, end, m) = (
            self.start_minute % 1440,
            self.end_minute % 1440,
            minute_of_day % 1440,
        );
        if start == end {
            true
        } else if start < end {
            (start..end).contains(&m)
        } else {
            m >= start || m < end
        }
    }
}

/// `[notifications]` in `config.toml`. Per-account and per-label rules live
/// with the account/label in the store.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationConfig {
    /// Master switch for OS notifications.
    pub enabled: bool,
    pub quiet_hours: QuietHours,
    /// Show the unread Inbox count on the Dock icon.
    pub dock_badge: bool,
    /// Include the snippet in the notification body (otherwise only sender
    /// and subject).
    pub show_preview: bool,
    pub sound: bool,
    /// Also show the notch popup for new mail (it is always used for
    /// one-time codes).
    pub notch_for_new_mail: bool,
    /// More new messages than this in one sync pass are summarised in one
    /// notification per account instead of one each.
    pub max_per_sync: u32,
}

impl Default for NotificationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            quiet_hours: QuietHours::default(),
            dock_badge: true,
            show_preview: true,
            sound: true,
            notch_for_new_mail: false,
            max_per_sync: 5,
        }
    }
}

/// Decide whether a newly arrived message is announced.
///
/// * `account_rule`: the account's rule.
/// * `label_rules`: the per-label overrides of that account (labels without
///   an override are simply absent).
/// * `message_labels`: the message's label ids.
/// * `minute_of_day`: local time now, for quiet hours.
///
/// Rules, in order:
/// 1. Notifications off, or quiet hours: no.
/// 2. Not unread, or sent/draft/spam/trash/chat: no.
/// 3. If any of the message's labels has an override of `None`: no (a muted
///    label always wins).
/// 4. If any of the message's labels has another override: yes iff at least
///    one of those overrides admits the message (`All` always does,
///    `InboxOnly` needs the Inbox label, `Important` the Important label).
/// 5. Otherwise the account rule decides.
pub fn should_notify(
    config: &NotificationConfig,
    account_rule: NotifyRule,
    label_rules: &[(LabelId, NotifyRule)],
    message_labels: &[LabelId],
    minute_of_day: u16,
) -> bool {
    should_notify_sender(
        config,
        account_rule,
        label_rules,
        message_labels,
        minute_of_day,
        false,
    )
}

/// [`should_notify`] for a message whose sender may be a VIP
/// (`Contact::vip`, A18). A VIP's mail skips rules 3 to 5: it is announced
/// whatever the account rule and the label overrides say (`None` and a
/// muted label included), and wherever it was filed. What still holds for
/// a VIP: the master switch, quiet hours, and rule 2 (only unread mail that
/// is not the user's own, a draft, spam, trash or chat). Blocked senders
/// never get here: the sync worker trashes their mail without announcing
/// it.
pub fn should_notify_sender(
    config: &NotificationConfig,
    account_rule: NotifyRule,
    label_rules: &[(LabelId, NotifyRule)],
    message_labels: &[LabelId],
    minute_of_day: u16,
    sender_is_vip: bool,
) -> bool {
    use system_labels::*;
    if !config.enabled || config.quiet_hours.contains(minute_of_day) {
        return false;
    }
    let has = |id: &str| message_labels.iter().any(|l| l.as_str() == id);
    if !has(UNREAD) || [SENT, DRAFT, SPAM, TRASH, CHAT].iter().any(|id| has(id)) {
        return false;
    }
    if sender_is_vip {
        return true;
    }
    let overrides: Vec<NotifyRule> = label_rules
        .iter()
        .filter(|(label, _)| message_labels.contains(label))
        .map(|(_, rule)| *rule)
        .collect();
    if overrides.contains(&NotifyRule::None) {
        return false;
    }
    if !overrides.is_empty() {
        return overrides.iter().any(|rule| rule.admits(message_labels));
    }
    account_rule.admits(message_labels)
}

/// Category identifiers registered with `UNUserNotificationCenter`.
pub const CATEGORY_NEW_MAIL: &str = "com.rumomail.app.new-mail";
pub const CATEGORY_ONE_TIME_CODE: &str = "com.rumomail.app.one-time-code";
/// RumoMail's own notes (the heartbeat's "worth knowing"); no buttons.
pub const CATEGORY_NOTE: &str = "com.rumomail.app.note";
/// Keys of the notification's `userInfo` dictionary.
pub const USER_INFO_ACCOUNT: &str = "account_id";
pub const USER_INFO_THREAD: &str = "thread_id";
pub const USER_INFO_MESSAGE: &str = "message_id";
/// `UNNotificationDefaultActionIdentifier`: the user clicked the banner.
pub const DEFAULT_ACTION_IDENTIFIER: &str = "com.apple.UNNotificationDefaultActionIdentifier";
/// `UNNotificationDismissActionIdentifier`.
pub const DISMISS_ACTION_IDENTIFIER: &str = "com.apple.UNNotificationDismissActionIdentifier";

/// What the user did with a notification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationAction {
    /// Clicked the notification itself: bring the app forward and open the
    /// thread.
    Open,
    Archive,
    MarkRead,
    /// Open the thread with a reply draft focused.
    Reply,
}

impl NotificationAction {
    /// The buttons attached to a new-mail notification, in order.
    pub const BUTTONS: [NotificationAction; 3] = [
        NotificationAction::Archive,
        NotificationAction::MarkRead,
        NotificationAction::Reply,
    ];

    /// The `UNNotificationAction` identifier.
    pub fn identifier(self) -> &'static str {
        match self {
            NotificationAction::Open => DEFAULT_ACTION_IDENTIFIER,
            NotificationAction::Archive => "com.rumomail.app.action.archive",
            NotificationAction::MarkRead => "com.rumomail.app.action.mark-read",
            NotificationAction::Reply => "com.rumomail.app.action.reply",
        }
    }

    /// Button title.
    pub fn title(self) -> &'static str {
        match self {
            NotificationAction::Open => "Open",
            NotificationAction::Archive => "Archive",
            NotificationAction::MarkRead => "Mark as Read",
            NotificationAction::Reply => "Reply",
        }
    }

    /// Map an action identifier from the notification centre delegate.
    /// `None` for dismissals and unknown identifiers.
    pub fn from_identifier(identifier: &str) -> Option<NotificationAction> {
        [
            NotificationAction::Open,
            NotificationAction::Archive,
            NotificationAction::MarkRead,
            NotificationAction::Reply,
        ]
        .into_iter()
        .find(|a| a.identifier() == identifier)
    }

    /// Whether handling the action needs the app in the foreground.
    pub fn brings_app_forward(self) -> bool {
        matches!(self, NotificationAction::Open | NotificationAction::Reply)
    }
}

/// A new-mail notification to post. Text fields are untrusted e-mail text:
/// they are shown as plain text only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailNotification {
    pub account_id: AccountId,
    /// Notification subtitle: the account's alias (or address).
    pub account_label: String,
    pub thread_id: ThreadId,
    pub message_id: MessageId,
    /// Title: sender display name or address.
    pub sender: String,
    pub subject: String,
    /// Body; empty when previews are off. Must already have any one-time
    /// code removed.
    pub snippet: String,
    pub sound: bool,
}

impl MailNotification {
    pub fn thread_key(&self) -> ThreadKey {
        ThreadKey::new(self.account_id, self.thread_id.clone())
    }

    /// `UNNotificationContent.threadIdentifier`: groups notifications of one
    /// conversation, and conversations of one account, together.
    pub fn group_identifier(&self) -> String {
        format!("{}/{}", self.account_id, self.thread_id)
    }

    /// The request identifier: one notification per message, so re-posting
    /// replaces rather than duplicates.
    pub fn request_identifier(&self) -> String {
        format!("mail/{}/{}", self.account_id, self.message_id)
    }
}

/// A short note from RumoMail itself (the heartbeat thought something was
/// worth knowing). Not about one message: clicking it only brings the app
/// forward. Plain text, already validated and capped by the caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoteNotification {
    /// Posting again with the same identifier replaces the note.
    pub identifier: String,
    pub title: String,
    pub body: String,
    pub sound: bool,
}

/// A notification announcing a detected one-time code.
///
/// `code` is `Some` only when `OtpConfig::show_code_in_notification` is on;
/// `Debug` never prints it.
#[derive(Clone, PartialEq, Eq)]
pub struct CodeNotification {
    pub account_id: AccountId,
    pub account_label: String,
    pub thread_id: ThreadId,
    pub message_id: MessageId,
    /// "GitHub", or the sender when the service is unknown.
    pub service: String,
    /// The code as displayed, if it may be shown.
    pub code: Option<String>,
    /// Whether the code was put on the clipboard (changes the wording).
    pub copied: bool,
}

impl std::fmt::Debug for CodeNotification {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodeNotification")
            .field("account_id", &self.account_id)
            .field("message_id", &self.message_id)
            .field("service", &self.service)
            .field("code", &self.code.as_ref().map(|_| "<redacted>"))
            .field("copied", &self.copied)
            .finish()
    }
}

/// The user's response to a notification, routed back into the app.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationResponse {
    pub action: NotificationAction,
    pub thread: ThreadKey,
    pub message_id: Option<MessageId>,
}

impl NotificationResponse {
    /// The mail action to apply through `MailService::apply` (and thereby
    /// the outbox), for the actions that are one. `Open` and `Reply` are UI
    /// navigation and return `None`.
    pub fn mail_action(&self) -> Option<MailAction> {
        let threads = vec![self.thread.clone()];
        match self.action {
            NotificationAction::Archive => Some(MailAction::Archive { threads }),
            NotificationAction::MarkRead => Some(MailAction::SetRead {
                threads,
                read: true,
            }),
            NotificationAction::Open | NotificationAction::Reply => None,
        }
    }
}

/// Whether macOS lets the app post notifications.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationAuthorization {
    /// The user has not been asked yet.
    #[default]
    NotDetermined,
    Authorized,
    /// Authorised without having been asked (quiet delivery).
    Provisional,
    Denied,
    /// Notifications cannot work in this process (not running from a signed
    /// `.app` bundle with a bundle identifier, e.g. `cargo run`).
    Unavailable,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(v: &[&str]) -> Vec<LabelId> {
        v.iter().map(|s| LabelId::new(*s)).collect()
    }

    const NOON: u16 = 12 * 60;

    #[test]
    fn quiet_hours_windows() {
        let off = QuietHours::default();
        assert!(!off.contains(23 * 60));
        let night = QuietHours {
            enabled: true,
            ..QuietHours::default()
        };
        assert!(night.contains(22 * 60));
        assert!(night.contains(23 * 60 + 59));
        assert!(night.contains(0));
        assert!(night.contains(6 * 60 + 59));
        assert!(!night.contains(7 * 60));
        assert!(!night.contains(NOON));
        assert!(!night.contains(21 * 60 + 59));
        let lunch = QuietHours {
            enabled: true,
            start_minute: 12 * 60,
            end_minute: 13 * 60,
        };
        assert!(lunch.contains(NOON) && lunch.contains(12 * 60 + 59));
        assert!(!lunch.contains(13 * 60) && !lunch.contains(11 * 60 + 59));
        let always = QuietHours {
            enabled: true,
            start_minute: 300,
            end_minute: 300,
        };
        assert!(always.contains(0) && always.contains(1439));
    }

    #[test]
    fn account_rules() {
        let cfg = NotificationConfig::default();
        let inbox = ids(&["INBOX", "UNREAD"]);
        let archived = ids(&["UNREAD", "Label_1"]);
        let important = ids(&["UNREAD", "IMPORTANT"]);
        let table = [
            (NotifyRule::All, &inbox, true),
            (NotifyRule::All, &archived, true),
            (NotifyRule::InboxOnly, &inbox, true),
            (NotifyRule::InboxOnly, &archived, false),
            (NotifyRule::Important, &inbox, false),
            (NotifyRule::Important, &important, true),
            (NotifyRule::None, &inbox, false),
        ];
        for (rule, labels, want) in table {
            assert_eq!(
                should_notify(&cfg, rule, &[], labels, NOON),
                want,
                "{rule:?} {labels:?}"
            );
        }
    }

    /// A18: a VIP's mail is announced where the rules would stay silent,
    /// but not when notifications are off, in quiet hours, or for mail that
    /// is read, sent, spam or trash.
    #[test]
    fn a_vip_sender_breaks_through_the_rules_but_not_the_switches() {
        let cfg = NotificationConfig::default();
        let muted = [(LabelId::new("Label_news"), NotifyRule::None)];
        let filed = ids(&["UNREAD", "Label_news"]);
        let inbox = ids(&["INBOX", "UNREAD"]);
        for (rule, rules, labels) in [
            (NotifyRule::None, &[][..], &inbox),
            (NotifyRule::InboxOnly, &[][..], &filed),
            (NotifyRule::Important, &[][..], &inbox),
            (NotifyRule::All, &muted[..], &filed),
        ] {
            assert!(!should_notify(&cfg, rule, rules, labels, NOON));
            assert!(
                should_notify_sender(&cfg, rule, rules, labels, NOON, true),
                "{rule:?} {labels:?}"
            );
            assert!(!should_notify_sender(
                &cfg, rule, rules, labels, NOON, false
            ));
        }
        let off = NotificationConfig {
            enabled: false,
            ..NotificationConfig::default()
        };
        assert!(!should_notify_sender(
            &off,
            NotifyRule::All,
            &[],
            &inbox,
            NOON,
            true
        ));
        let quiet = NotificationConfig {
            quiet_hours: QuietHours {
                enabled: true,
                ..QuietHours::default()
            },
            ..NotificationConfig::default()
        };
        assert!(!should_notify_sender(
            &quiet,
            NotifyRule::All,
            &[],
            &inbox,
            23 * 60,
            true
        ));
        for labels in [
            ids(&["INBOX"]),
            ids(&["INBOX", "UNREAD", "SENT"]),
            ids(&["UNREAD", "SPAM"]),
            ids(&["UNREAD", "TRASH"]),
        ] {
            assert!(
                !should_notify_sender(&cfg, NotifyRule::All, &[], &labels, NOON, true),
                "{labels:?}"
            );
        }
    }

    #[test]
    fn never_for_read_sent_spam_trash_or_when_off() {
        let cfg = NotificationConfig::default();
        for labels in [
            ids(&["INBOX"]),
            ids(&["INBOX", "UNREAD", "SENT"]),
            ids(&["UNREAD", "SPAM"]),
            ids(&["UNREAD", "TRASH"]),
            ids(&["UNREAD", "DRAFT"]),
        ] {
            assert!(
                !should_notify(&cfg, NotifyRule::All, &[], &labels, NOON),
                "{labels:?}"
            );
        }
        let inbox = ids(&["INBOX", "UNREAD"]);
        let off = NotificationConfig {
            enabled: false,
            ..NotificationConfig::default()
        };
        assert!(!should_notify(&off, NotifyRule::All, &[], &inbox, NOON));
        let quiet = NotificationConfig {
            quiet_hours: QuietHours {
                enabled: true,
                ..QuietHours::default()
            },
            ..NotificationConfig::default()
        };
        assert!(!should_notify(
            &quiet,
            NotifyRule::All,
            &[],
            &inbox,
            23 * 60
        ));
        assert!(should_notify(&quiet, NotifyRule::All, &[], &inbox, NOON));
    }

    #[test]
    fn label_overrides() {
        let cfg = NotificationConfig::default();
        let rules = vec![
            (LabelId::new("Label_news"), NotifyRule::None),
            (LabelId::new("Label_vip"), NotifyRule::All),
            (LabelId::new("Label_team"), NotifyRule::Important),
        ];
        // Muted label wins even in the Inbox and even with a VIP label.
        assert!(!should_notify(
            &cfg,
            NotifyRule::All,
            &rules,
            &ids(&["INBOX", "UNREAD", "Label_news"]),
            NOON
        ));
        assert!(!should_notify(
            &cfg,
            NotifyRule::All,
            &rules,
            &ids(&["UNREAD", "Label_news", "Label_vip"]),
            NOON
        ));
        // An `All` label notifies although the account says none / inbox only.
        assert!(should_notify(
            &cfg,
            NotifyRule::None,
            &rules,
            &ids(&["UNREAD", "Label_vip"]),
            NOON
        ));
        // An `Important` label needs the Important flag...
        assert!(!should_notify(
            &cfg,
            NotifyRule::All,
            &rules,
            &ids(&["INBOX", "UNREAD", "Label_team"]),
            NOON
        ));
        assert!(should_notify(
            &cfg,
            NotifyRule::None,
            &rules,
            &ids(&["UNREAD", "IMPORTANT", "Label_team"]),
            NOON
        ));
        // ...unless another override admits it.
        assert!(should_notify(
            &cfg,
            NotifyRule::None,
            &rules,
            &ids(&["UNREAD", "Label_team", "Label_vip"]),
            NOON
        ));
        // Overrides on labels the message does not carry are irrelevant.
        assert!(should_notify(
            &cfg,
            NotifyRule::InboxOnly,
            &rules,
            &ids(&["INBOX", "UNREAD"]),
            NOON
        ));
    }

    #[test]
    fn actions_map_to_identifiers_and_mail_actions() {
        for a in NotificationAction::BUTTONS {
            assert_eq!(NotificationAction::from_identifier(a.identifier()), Some(a));
            assert!(!a.title().is_empty());
        }
        assert_eq!(
            NotificationAction::from_identifier(DEFAULT_ACTION_IDENTIFIER),
            Some(NotificationAction::Open)
        );
        assert_eq!(
            NotificationAction::from_identifier(DISMISS_ACTION_IDENTIFIER),
            None
        );
        assert_eq!(NotificationAction::from_identifier("bogus"), None);

        let thread = ThreadKey::new(AccountId(2), "t9");
        let response = |action| NotificationResponse {
            action,
            thread: thread.clone(),
            message_id: None,
        };
        assert_eq!(
            response(NotificationAction::Archive).mail_action(),
            Some(MailAction::Archive {
                threads: vec![thread.clone()]
            })
        );
        assert_eq!(
            response(NotificationAction::MarkRead).mail_action(),
            Some(MailAction::SetRead {
                threads: vec![thread.clone()],
                read: true
            })
        );
        assert_eq!(response(NotificationAction::Open).mail_action(), None);
        assert_eq!(response(NotificationAction::Reply).mail_action(), None);
        assert!(NotificationAction::Reply.brings_app_forward());
        assert!(!NotificationAction::Archive.brings_app_forward());
    }

    #[test]
    fn identifiers_and_redacted_debug() {
        let n = MailNotification {
            account_id: AccountId(2),
            account_label: "Work".into(),
            thread_id: ThreadId::new("t9"),
            message_id: MessageId::new("m3"),
            sender: "Ada".into(),
            subject: "Hi".into(),
            snippet: String::new(),
            sound: true,
        };
        assert_eq!(n.group_identifier(), "2/t9");
        assert_eq!(n.request_identifier(), "mail/2/m3");
        assert_eq!(n.thread_key(), ThreadKey::new(AccountId(2), "t9"));
        let c = CodeNotification {
            account_id: AccountId(2),
            account_label: "Work".into(),
            thread_id: ThreadId::new("t9"),
            message_id: MessageId::new("m3"),
            service: "GitHub".into(),
            code: Some("493 817".into()),
            copied: true,
        };
        let dbg = format!("{c:?}");
        assert!(!dbg.contains("493") && dbg.contains("<redacted>"));
    }
}
