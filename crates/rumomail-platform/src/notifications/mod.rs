//! Native notifications (requirement F): `UNUserNotificationCenter` with
//! categories and action buttons, a delegate that turns responses into
//! [`PlatformEvent::NotificationActivated`], and the Dock badge.
//!
//! The text that goes into a notification and the mapping of a response back
//! to a [`NotificationResponse`] are pure functions in this module, tested
//! without macOS. The part that talks to the notification centre is
//! [`UserNotifier`].
//!
//! **Bundle requirement.** `UNUserNotificationCenter` only exists for a
//! process that runs from an `.app` bundle with a bundle identifier and a
//! code signature (ad-hoc is enough to post; see `PLATFORM.md`). Anywhere
//! else (`cargo run`, tests) [`UserNotifier`] reports
//! [`NotificationAuthorization::Unavailable`], posting returns an error, and
//! nothing crashes. The Dock badge works without a bundle.
//!
//! [`PlatformEvent::NotificationActivated`]: rumomail_core::platform::PlatformEvent::NotificationActivated
//! [`NotificationAuthorization::Unavailable`]: rumomail_core::notify::NotificationAuthorization::Unavailable

#[cfg(target_os = "macos")]
mod center;

#[cfg(target_os = "macos")]
pub use center::UserNotifier;

#[cfg(not(target_os = "macos"))]
pub use unavailable::UserNotifier;

#[cfg(not(target_os = "macos"))]
mod unavailable {
    use super::{CodeNotification, MailNotification, ThreadKey};
    use rumomail_core::event::EventBus;
    use rumomail_core::notify::NotificationAuthorization;
    use rumomail_core::platform::{Notifier, PlatformEvent};
    use rumomail_core::{Error, Result};
    use std::sync::Arc;

    pub struct UserNotifier;

    impl UserNotifier {
        pub fn new(_: Arc<EventBus<PlatformEvent>>) -> Self {
            Self
        }
    }

    impl Notifier for UserNotifier {
        fn authorization(&self) -> NotificationAuthorization {
            NotificationAuthorization::Unavailable
        }

        fn request_authorization(&self) {}

        fn post_mail(&self, _: &MailNotification) -> Result<()> {
            Err(Error::Io(
                "notifications are only available on macOS".into(),
            ))
        }

        fn post_code(&self, _: &CodeNotification) -> Result<()> {
            Err(Error::Io(
                "notifications are only available on macOS".into(),
            ))
        }

        fn withdraw_thread(&self, _: &ThreadKey) {}

        fn set_badge(&self, _: u32) {}
    }
}

use rumomail_core::ids::{AccountId, MessageId, ThreadKey};
use rumomail_core::notify::{
    CATEGORY_NEW_MAIL, CATEGORY_NOTE, CATEGORY_ONE_TIME_CODE, CodeNotification, MailNotification,
    NoteNotification, NotificationAction, NotificationResponse,
};

/// Longest title/subtitle shown, in characters.
pub const MAX_TITLE_CHARS: usize = 100;
/// Longest body shown, in characters.
pub const MAX_BODY_CHARS: usize = 300;

/// Everything a notification request is made of. Text fields are plain text,
/// single-spaced, bounded, free of control characters.
#[derive(Clone, PartialEq, Eq)]
pub struct Content {
    /// Request identifier: posting again with the same one replaces.
    pub identifier: String,
    pub title: String,
    pub subtitle: String,
    pub body: String,
    /// Groups notifications in Notification Centre.
    pub thread_identifier: String,
    pub category: &'static str,
    pub account_id: AccountId,
    pub thread_id: String,
    pub message_id: String,
    pub sound: bool,
}

/// `body` may contain a one-time code, so `Debug` leaves it out.
impl std::fmt::Debug for Content {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Content")
            .field("identifier", &self.identifier)
            .field("category", &self.category)
            .field("thread_identifier", &self.thread_identifier)
            .finish_non_exhaustive()
    }
}

/// Make untrusted text safe and compact for a notification: control
/// characters and bidirectional overrides removed, whitespace collapsed,
/// truncated with an ellipsis.
pub fn clean(text: &str, max_chars: usize) -> String {
    let mut collapsed = String::with_capacity(text.len());
    let mut pending_space = false;
    for c in text.chars() {
        if c.is_whitespace() || c.is_control() {
            pending_space = !collapsed.is_empty();
            continue;
        }
        // Zero-width characters and bidirectional overrides.
        if matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
        {
            continue;
        }
        if std::mem::take(&mut pending_space) {
            collapsed.push(' ');
        }
        collapsed.push(c);
    }
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let mut out: String = collapsed
        .chars()
        .take(max_chars.saturating_sub(1))
        .collect();
    out.truncate(out.trim_end().len());
    out.push('…');
    out
}

/// The notification for a new message: sender as title, account alias as
/// subtitle, subject and (if present) snippet as body.
pub fn mail_content(n: &MailNotification) -> Content {
    let subject = clean(&n.subject, MAX_TITLE_CHARS);
    let snippet = clean(&n.snippet, MAX_BODY_CHARS);
    let subject = if subject.is_empty() {
        "(no subject)".to_owned()
    } else {
        subject
    };
    let body = if snippet.is_empty() {
        subject
    } else {
        // Subject on its own line, the preview below it.
        format!("{subject}\n{snippet}")
    };
    let sender = clean(&n.sender, MAX_TITLE_CHARS);
    Content {
        identifier: n.request_identifier(),
        title: if sender.is_empty() {
            "New mail".to_owned()
        } else {
            sender
        },
        subtitle: clean(&n.account_label, MAX_TITLE_CHARS),
        body,
        thread_identifier: n.group_identifier(),
        category: CATEGORY_NEW_MAIL,
        account_id: n.account_id,
        thread_id: n.thread_id.as_str().to_owned(),
        message_id: n.message_id.as_str().to_owned(),
        sound: n.sound,
    }
}

/// One of RumoMail's own notes. No account, thread or message: a click only
/// brings the app forward (`parse_response` ignores it).
pub fn note_content(n: &NoteNotification) -> Content {
    let title = clean(&n.title, MAX_TITLE_CHARS);
    Content {
        identifier: format!("note/{}", clean(&n.identifier, 80)),
        title: if title.is_empty() {
            "RumoMail".to_owned()
        } else {
            title
        },
        subtitle: String::new(),
        body: clean(&n.body, MAX_BODY_CHARS),
        thread_identifier: "note".to_owned(),
        category: CATEGORY_NOTE,
        account_id: AccountId(0),
        thread_id: String::new(),
        message_id: String::new(),
        sound: n.sound,
    }
}

/// Request identifier of a one-time-code notification.
pub fn code_request_identifier(n: &CodeNotification) -> String {
    format!("code/{}/{}", n.account_id, n.message_id)
}

/// The notification for a detected one-time code. The code itself appears
/// only when the caller put it into [`CodeNotification::code`] (the
/// `show_code_in_notification` setting).
pub fn code_content(n: &CodeNotification) -> Content {
    let service = clean(&n.service, 60);
    let title = if service.is_empty() {
        "Verification code".to_owned()
    } else {
        format!("{service} verification code")
    };
    let body = match (&n.code, n.copied) {
        (Some(code), true) => format!("{} — copied to the clipboard", clean(code, 24)),
        (Some(code), false) => clean(code, 24),
        (None, true) => "Copied to the clipboard.".to_owned(),
        (None, false) => "A code arrived. Open RumoMail to see it.".to_owned(),
    };
    Content {
        identifier: code_request_identifier(n),
        title,
        subtitle: clean(&n.account_label, MAX_TITLE_CHARS),
        body,
        thread_identifier: format!("{}/{}", n.account_id, n.thread_id),
        category: CATEGORY_ONE_TIME_CODE,
        account_id: n.account_id,
        thread_id: n.thread_id.as_str().to_owned(),
        message_id: n.message_id.as_str().to_owned(),
        sound: true,
    }
}

/// Map what the notification-centre delegate received to a response for the
/// app. `None` for dismissals, unknown actions and notifications that do not
/// carry RumoMail's `userInfo` (nothing can be done with those).
///
/// The `userInfo` values come back from the system exactly as RumoMail stored
/// them, but they are still validated: ids are bounded and free of control
/// characters.
pub fn parse_response(
    action_identifier: &str,
    account_id: Option<i64>,
    thread_id: Option<&str>,
    message_id: Option<&str>,
) -> Option<NotificationResponse> {
    let action = NotificationAction::from_identifier(action_identifier)?;
    let account_id = account_id.filter(|id| *id > 0)?;
    let valid = |id: &&str| !id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control);
    let thread_id = thread_id.filter(valid)?;
    Some(NotificationResponse {
        action,
        thread: ThreadKey::new(AccountId(account_id), thread_id),
        message_id: message_id.filter(valid).map(MessageId::new),
    })
}

/// The Dock badge text for an unread count (`None` clears the badge).
pub fn badge_label(unread: u32) -> Option<String> {
    match unread {
        0 => None,
        1..=9_999 => Some(unread.to_string()),
        _ => Some("9999+".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumomail_core::ids::ThreadId;
    use rumomail_core::notify::{DEFAULT_ACTION_IDENTIFIER, DISMISS_ACTION_IDENTIFIER};

    fn mail() -> MailNotification {
        MailNotification {
            account_id: AccountId(2),
            account_label: "Work".into(),
            thread_id: ThreadId::new("18c2"),
            message_id: MessageId::new("18c9"),
            sender: "Grace Hopper".into(),
            subject: "Lunch on Thursday?".into(),
            snippet: "Are you free at noon? I booked a table.".into(),
            sound: true,
        }
    }

    #[test]
    fn mail_content_layout() {
        let c = mail_content(&mail());
        assert_eq!(c.title, "Grace Hopper");
        assert_eq!(c.subtitle, "Work");
        assert_eq!(
            c.body,
            "Lunch on Thursday?\nAre you free at noon? I booked a table."
        );
        assert_eq!(c.identifier, "mail/2/18c9");
        assert_eq!(c.thread_identifier, "2/18c2");
        assert_eq!(c.category, CATEGORY_NEW_MAIL);
        assert_eq!(
            (c.thread_id.as_str(), c.message_id.as_str()),
            ("18c2", "18c9")
        );
        assert!(c.sound);
    }

    #[test]
    fn previews_off_and_empty_fields() {
        let mut n = mail();
        n.snippet.clear();
        assert_eq!(mail_content(&n).body, "Lunch on Thursday?");
        n.subject.clear();
        n.sender = "  ".into();
        let c = mail_content(&n);
        assert_eq!(
            (c.title.as_str(), c.body.as_str()),
            ("New mail", "(no subject)")
        );
    }

    #[test]
    fn untrusted_text_is_cleaned_and_bounded() {
        let mut n = mail();
        n.sender = "Evil\u{202e}\nSender\u{0}".into();
        n.subject = "A".repeat(500);
        n.snippet = "line one\r\n\r\n   line\ttwo".into();
        let c = mail_content(&n);
        assert_eq!(c.title, "Evil Sender");
        assert!(c.body.chars().count() <= MAX_TITLE_CHARS + 1 + MAX_BODY_CHARS);
        assert_eq!(c.body.lines().count(), 2);
        assert_eq!(c.body.lines().nth(1), Some("line one line two"));
        assert!(!c.body.contains('\t') && !c.body.contains('\r'));
        assert_eq!(clean("a  b\n\nc", 100), "a b c");
        assert_eq!(clean("abcdefghij", 5), "abcd…");
        assert_eq!(clean("abc", 5), "abc");
        assert_eq!(clean("", 5), "");
    }

    fn code(code: Option<&str>, copied: bool) -> CodeNotification {
        CodeNotification {
            account_id: AccountId(1),
            account_label: "Personal".into(),
            thread_id: ThreadId::new("t7"),
            message_id: MessageId::new("m7"),
            service: "GitHub".into(),
            code: code.map(str::to_owned),
            copied,
        }
    }

    #[test]
    fn code_content_shows_the_code_only_when_given() {
        let hidden = code_content(&code(None, true));
        assert_eq!(hidden.title, "GitHub verification code");
        assert_eq!(hidden.body, "Copied to the clipboard.");
        assert_eq!(hidden.subtitle, "Personal");
        assert_eq!(hidden.category, CATEGORY_ONE_TIME_CODE);
        assert_eq!(hidden.identifier, "code/1/m7");

        let shown = code_content(&code(Some("493 817"), true));
        assert_eq!(shown.body, "493 817 — copied to the clipboard");
        assert_eq!(code_content(&code(Some("493 817"), false)).body, "493 817");
        assert_eq!(
            code_content(&code(None, false)).body,
            "A code arrived. Open RumoMail to see it."
        );
        // Debug of the content never prints the body.
        assert!(!format!("{shown:?}").contains("493"));

        let mut unknown = code(None, true);
        unknown.service = String::new();
        assert_eq!(code_content(&unknown).title, "Verification code");
    }

    #[test]
    fn responses_map_to_actions() {
        let r = parse_response(
            NotificationAction::Archive.identifier(),
            Some(2),
            Some("18c2"),
            Some("18c9"),
        )
        .unwrap();
        assert_eq!(r.action, NotificationAction::Archive);
        assert_eq!(r.thread, ThreadKey::new(AccountId(2), "18c2"));
        assert_eq!(r.message_id, Some(MessageId::new("18c9")));
        assert!(r.mail_action().is_some());

        let open = parse_response(DEFAULT_ACTION_IDENTIFIER, Some(2), Some("18c2"), None).unwrap();
        assert_eq!(open.action, NotificationAction::Open);
        assert_eq!(open.message_id, None);
        assert!(open.mail_action().is_none());

        for action in NotificationAction::BUTTONS {
            assert!(parse_response(action.identifier(), Some(1), Some("t"), None).is_some());
        }
    }

    #[test]
    fn bad_responses_are_dropped() {
        assert_eq!(
            parse_response(DISMISS_ACTION_IDENTIFIER, Some(2), Some("t"), None),
            None
        );
        assert_eq!(
            parse_response("something.else", Some(2), Some("t"), None),
            None
        );
        assert_eq!(
            parse_response(DEFAULT_ACTION_IDENTIFIER, None, Some("t"), None),
            None
        );
        assert_eq!(
            parse_response(DEFAULT_ACTION_IDENTIFIER, Some(0), Some("t"), None),
            None
        );
        assert_eq!(
            parse_response(DEFAULT_ACTION_IDENTIFIER, Some(2), None, None),
            None
        );
        assert_eq!(
            parse_response(DEFAULT_ACTION_IDENTIFIER, Some(2), Some(""), None),
            None
        );
        assert_eq!(
            parse_response(DEFAULT_ACTION_IDENTIFIER, Some(2), Some("a\nb"), None),
            None
        );
        let long = "x".repeat(300);
        assert_eq!(
            parse_response(DEFAULT_ACTION_IDENTIFIER, Some(2), Some(&long), None),
            None
        );
        // A bad message id does not invalidate the response.
        let r = parse_response(DEFAULT_ACTION_IDENTIFIER, Some(2), Some("t"), Some("")).unwrap();
        assert_eq!(r.message_id, None);
    }

    #[test]
    fn badge_labels() {
        assert_eq!(badge_label(0), None);
        assert_eq!(badge_label(1).as_deref(), Some("1"));
        assert_eq!(badge_label(9_999).as_deref(), Some("9999"));
        assert_eq!(badge_label(10_000).as_deref(), Some("9999+"));
    }
}
