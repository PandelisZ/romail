//! The `UNUserNotificationCenter` side of notifications.

use super::{Content, badge_label, code_content, mail_content, note_content, parse_response};
use crate::main_thread::on_main;
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_app_kit::NSApplication;
use objc2_foundation::{
    NSArray, NSBundle, NSError, NSMutableDictionary, NSNumber, NSSet, NSString,
};
use objc2_user_notifications::{
    UNAuthorizationOptions, UNAuthorizationStatus, UNMutableNotificationContent, UNNotification,
    UNNotificationAction, UNNotificationActionOptions, UNNotificationCategory,
    UNNotificationCategoryOptions, UNNotificationPresentationOptions, UNNotificationRequest,
    UNNotificationResponse, UNNotificationSettings, UNNotificationSound, UNUserNotificationCenter,
    UNUserNotificationCenterDelegate,
};
use rumomail_core::error::{Error, Result};
use rumomail_core::event::EventBus;
use rumomail_core::ids::ThreadKey;
use rumomail_core::notify::{
    CATEGORY_NEW_MAIL, CATEGORY_ONE_TIME_CODE, CodeNotification, MailNotification,
    NoteNotification, NotificationAction, NotificationAuthorization, USER_INFO_ACCOUNT,
    USER_INFO_MESSAGE, USER_INFO_THREAD,
};
use rumomail_core::platform::{Notifier, PlatformEvent};
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

/// State shared between the notifier, the delegate and completion blocks.
struct Shared {
    events: Arc<EventBus<PlatformEvent>>,
    authorization: AtomicU8,
    /// The process can use `UNUserNotificationCenter` at all.
    available: bool,
}

impl Shared {
    fn authorization(&self) -> NotificationAuthorization {
        decode(self.authorization.load(Ordering::Relaxed))
    }

    fn set_authorization(&self, authorization: NotificationAuthorization) {
        let previous = self
            .authorization
            .swap(encode(authorization), Ordering::Relaxed);
        if decode(previous) != authorization {
            self.events
                .publish(PlatformEvent::AuthorizationChanged { authorization });
        }
    }

    /// Ask the notification centre for the current settings (asynchronous).
    fn refresh(self: &Arc<Self>) {
        if !self.available {
            return;
        }
        let shared = self.clone();
        let block = RcBlock::new(move |settings: NonNull<UNNotificationSettings>| {
            // SAFETY: the centre passes a valid settings object for the
            // duration of the block.
            let status = unsafe { settings.as_ref() }.authorizationStatus();
            shared.set_authorization(map_status(status));
        });
        UNUserNotificationCenter::currentNotificationCenter()
            .getNotificationSettingsWithCompletionHandler(&block);
    }
}

fn encode(a: NotificationAuthorization) -> u8 {
    match a {
        NotificationAuthorization::NotDetermined => 0,
        NotificationAuthorization::Authorized => 1,
        NotificationAuthorization::Provisional => 2,
        NotificationAuthorization::Denied => 3,
        NotificationAuthorization::Unavailable => 4,
    }
}

fn decode(v: u8) -> NotificationAuthorization {
    match v {
        1 => NotificationAuthorization::Authorized,
        2 => NotificationAuthorization::Provisional,
        3 => NotificationAuthorization::Denied,
        4 => NotificationAuthorization::Unavailable,
        _ => NotificationAuthorization::NotDetermined,
    }
}

fn map_status(status: UNAuthorizationStatus) -> NotificationAuthorization {
    if status == UNAuthorizationStatus::Authorized || status == UNAuthorizationStatus::Ephemeral {
        NotificationAuthorization::Authorized
    } else if status == UNAuthorizationStatus::Provisional {
        NotificationAuthorization::Provisional
    } else if status == UNAuthorizationStatus::Denied {
        NotificationAuthorization::Denied
    } else {
        NotificationAuthorization::NotDetermined
    }
}

/// Whether this process may use `UNUserNotificationCenter`: it must run from
/// an `.app` bundle that has a bundle identifier. (Asking for the current
/// notification centre anywhere else raises an Objective-C exception.)
pub(crate) fn notification_center_available() -> bool {
    crate::running_from_app_bundle() && NSBundle::mainBundle().bundleIdentifier().is_some()
}

struct DelegateIvars {
    shared: Arc<Shared>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; the class does not
    // implement Drop. Its only state is an `Arc` of `Send + Sync` data, so
    // it does not matter on which thread the centre calls it.
    #[unsafe(super(NSObject))]
    #[name = "RumoMailNotificationDelegate"]
    #[ivars = DelegateIvars]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl UNUserNotificationCenterDelegate for Delegate {
        /// Show banners while RumoMail is frontmost too.
        #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
        fn will_present(
            &self,
            _center: &UNUserNotificationCenter,
            _notification: &UNNotification,
            completion_handler: &block2::DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
        ) {
            completion_handler.call((UNNotificationPresentationOptions::Banner
                | UNNotificationPresentationOptions::List
                | UNNotificationPresentationOptions::Sound,));
        }

        /// The user clicked a notification or one of its buttons.
        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        fn did_receive(
            &self,
            _center: &UNUserNotificationCenter,
            response: &UNNotificationResponse,
            completion_handler: &block2::DynBlock<dyn Fn()>,
        ) {
            let action = response.actionIdentifier().to_string();
            let info = response.notification().request().content().userInfo();
            let (account, thread, message) = read_user_info(&info);
            if let Some(response) =
                parse_response(&action, account, thread.as_deref(), message.as_deref())
            {
                if response.action.brings_app_forward() {
                    on_main(|mtm| {
                        #[allow(deprecated)]
                        NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
                    });
                }
                self.ivars()
                    .shared
                    .events
                    .publish(PlatformEvent::NotificationActivated { response });
            }
            completion_handler.call(());
        }
    }
);

impl Delegate {
    fn new(shared: Arc<Shared>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(DelegateIvars { shared });
        // SAFETY: plain NSObject initialisation.
        unsafe { msg_send![super(this), init] }
    }
}

/// Read RumoMail's keys out of a notification's `userInfo`.
fn read_user_info(
    info: &objc2_foundation::NSDictionary,
) -> (Option<i64>, Option<String>, Option<String>) {
    let get = |key: &str| -> Option<Retained<AnyObject>> {
        // SAFETY: `objectForKey:` with an NSString key returns an object or nil.
        unsafe { msg_send![info, objectForKey: &*NSString::from_str(key)] }
    };
    let string =
        |key: &str| get(key).and_then(|o| o.downcast_ref::<NSString>().map(|s| s.to_string()));
    let account =
        get(USER_INFO_ACCOUNT).and_then(|o| o.downcast_ref::<NSNumber>().map(|n| n.as_i64()));
    (account, string(USER_INFO_THREAD), string(USER_INFO_MESSAGE))
}

/// [`Notifier`] on `UNUserNotificationCenter`, plus the Dock badge.
///
/// Create it once, early during launch (before the run loop starts if
/// possible): it installs the notification-centre delegate, and macOS only
/// delivers the response that launched the app to a delegate that is in
/// place by the end of launch.
///
/// Emits [`PlatformEvent::NotificationActivated`] and
/// [`PlatformEvent::AuthorizationChanged`]; the "posted"/"badge" events are
/// the integration pipeline's to emit.
#[derive(Clone)]
pub struct UserNotifier {
    shared: Arc<Shared>,
}

impl UserNotifier {
    pub fn new(events: Arc<EventBus<PlatformEvent>>) -> Self {
        let available = notification_center_available();
        let shared = Arc::new(Shared {
            events,
            authorization: AtomicU8::new(encode(if available {
                NotificationAuthorization::NotDetermined
            } else {
                NotificationAuthorization::Unavailable
            })),
            available,
        });
        if available {
            let center = UNUserNotificationCenter::currentNotificationCenter();
            // The centre keeps only a weak reference to its delegate; ours
            // lives as long as the process.
            let delegate = Retained::into_raw(Delegate::new(shared.clone()));
            // SAFETY: just created, never released.
            let delegate: &Delegate = unsafe { &*delegate };
            center.setDelegate(Some(ProtocolObject::from_ref(delegate)));
            center.setNotificationCategories(&categories());
            shared.refresh();
        }
        Self { shared }
    }

    /// Whether notifications can work in this process at all.
    pub fn is_available(&self) -> bool {
        self.shared.available
    }

    /// Re-read the permission state (e.g. when the app becomes active: the
    /// user may have changed it in System Settings).
    pub fn refresh_authorization(&self) {
        self.shared.refresh();
    }

    fn post(&self, content: Content) -> Result<()> {
        if !self.shared.available {
            return Err(Error::Io(
                "notifications need the app bundle (not available under cargo run)".into(),
            ));
        }
        if self.shared.authorization() == NotificationAuthorization::Denied {
            return Err(Error::Io(
                "notifications are turned off for RumoMail in System Settings".into(),
            ));
        }
        let request = build_request(&content);
        let shared = self.shared.clone();
        let block = RcBlock::new(move |error: *mut NSError| {
            if !error.is_null() {
                // SAFETY: non-null error objects passed to completion
                // handlers are valid for the duration of the call.
                let code = unsafe { &*error }.code();
                // The error says "not allowed" and the like; it never
                // contains notification text.
                tracing::warn!(code, "the notification centre rejected a notification");
                shared.refresh();
            }
        });
        UNUserNotificationCenter::currentNotificationCenter()
            .addNotificationRequest_withCompletionHandler(&request, Some(&block));
        Ok(())
    }
}

fn categories() -> Retained<NSSet<UNNotificationCategory>> {
    let actions: Vec<Retained<UNNotificationAction>> = NotificationAction::BUTTONS
        .iter()
        .map(|action| {
            let options = if action.brings_app_forward() {
                UNNotificationActionOptions::Foreground
            } else {
                UNNotificationActionOptions::empty()
            };
            UNNotificationAction::actionWithIdentifier_title_options(
                &NSString::from_str(action.identifier()),
                &NSString::from_str(action.title()),
                options,
            )
        })
        .collect();
    let no_intents = NSArray::<NSString>::new();
    let mail = UNNotificationCategory::categoryWithIdentifier_actions_intentIdentifiers_options(
        &NSString::from_str(CATEGORY_NEW_MAIL),
        &NSArray::from_retained_slice(&actions),
        &no_intents,
        UNNotificationCategoryOptions::empty(),
    );
    // One-time codes: no buttons; with previews hidden (lock screen) not
    // even the title is shown.
    let code = UNNotificationCategory::categoryWithIdentifier_actions_intentIdentifiers_options(
        &NSString::from_str(CATEGORY_ONE_TIME_CODE),
        &NSArray::new(),
        &no_intents,
        UNNotificationCategoryOptions::empty(),
    );
    NSSet::from_retained_slice(&[mail, code])
}

fn build_request(content: &Content) -> Retained<UNNotificationRequest> {
    let c = UNMutableNotificationContent::new();
    c.setTitle(&NSString::from_str(&content.title));
    c.setSubtitle(&NSString::from_str(&content.subtitle));
    c.setBody(&NSString::from_str(&content.body));
    c.setThreadIdentifier(&NSString::from_str(&content.thread_identifier));
    c.setCategoryIdentifier(&NSString::from_str(content.category));
    if content.sound {
        c.setSound(Some(&UNNotificationSound::defaultSound()));
    }
    let info = NSMutableDictionary::<NSString, AnyObject>::new();
    let set = |key: &str, value: &AnyObject| {
        // SAFETY: NSString keys and property-list values, as `userInfo`
        // requires.
        let _: () =
            unsafe { msg_send![&info, setObject: value, forKey: &*NSString::from_str(key)] };
    };
    set(USER_INFO_ACCOUNT, &NSNumber::new_i64(content.account_id.0));
    set(USER_INFO_THREAD, &NSString::from_str(&content.thread_id));
    set(USER_INFO_MESSAGE, &NSString::from_str(&content.message_id));
    // SAFETY: the dictionary holds only NSString keys and property-list
    // values.
    let _: () = unsafe { msg_send![&c, setUserInfo: &*info] };
    UNNotificationRequest::requestWithIdentifier_content_trigger(
        &NSString::from_str(&content.identifier),
        &c,
        None,
    )
}

impl Notifier for UserNotifier {
    fn authorization(&self) -> NotificationAuthorization {
        self.shared.authorization()
    }

    fn request_authorization(&self) {
        if !self.shared.available {
            return;
        }
        let shared = self.shared.clone();
        let block = RcBlock::new(move |_granted: Bool, _error: *mut NSError| {
            // Read the real state rather than trusting `granted`: it also
            // covers "provisional" and later changes.
            shared.refresh();
        });
        UNUserNotificationCenter::currentNotificationCenter()
            .requestAuthorizationWithOptions_completionHandler(
                UNAuthorizationOptions::Alert
                    | UNAuthorizationOptions::Sound
                    | UNAuthorizationOptions::Badge,
                &block,
            );
    }

    fn post_mail(&self, notification: &MailNotification) -> Result<()> {
        self.post(mail_content(notification))
    }

    fn post_code(&self, notification: &CodeNotification) -> Result<()> {
        self.post(code_content(notification))
    }

    fn post_note(&self, note: &NoteNotification) -> Result<()> {
        self.post(note_content(note))
    }

    fn withdraw_thread(&self, thread: &ThreadKey) {
        if !self.shared.available {
            return;
        }
        let thread = thread.clone();
        let block = RcBlock::new(move |delivered: NonNull<NSArray<UNNotification>>| {
            // SAFETY: valid for the duration of the block.
            let delivered = unsafe { delivered.as_ref() };
            let stale: Vec<Retained<NSString>> = delivered
                .iter()
                .filter(|n| {
                    let info = n.request().content().userInfo();
                    let (account, thread_id, _) = read_user_info(&info);
                    account == Some(thread.account_id.0)
                        && thread_id.as_deref() == Some(thread.thread_id.as_str())
                })
                .map(|n| n.request().identifier())
                .collect();
            if !stale.is_empty() {
                UNUserNotificationCenter::currentNotificationCenter()
                    .removeDeliveredNotificationsWithIdentifiers(&NSArray::from_retained_slice(
                        &stale,
                    ));
            }
        });
        UNUserNotificationCenter::currentNotificationCenter()
            .getDeliveredNotificationsWithCompletionHandler(&block);
    }

    fn set_badge(&self, unread: u32) {
        on_main(move |mtm| {
            let label = badge_label(unread).map(|l| NSString::from_str(&l));
            NSApplication::sharedApplication(mtm)
                .dockTile()
                .setBadgeLabel(label.as_deref());
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_outside_an_app_bundle() {
        // Tests run from target/: no bundle, so no notification centre, and
        // crucially no crash from asking for one.
        assert!(!notification_center_available());
        let events = Arc::new(EventBus::new());
        let notifier = UserNotifier::new(events);
        assert!(!notifier.is_available());
        assert_eq!(
            notifier.authorization(),
            NotificationAuthorization::Unavailable
        );
        notifier.request_authorization();
        notifier.refresh_authorization();
        notifier.withdraw_thread(&ThreadKey::new(rumomail_core::AccountId(1), "t"));
        let error = notifier
            .post_mail(&MailNotification {
                account_id: rumomail_core::AccountId(1),
                account_label: "Work".into(),
                thread_id: rumomail_core::ThreadId::new("t"),
                message_id: rumomail_core::MessageId::new("m"),
                sender: "Grace".into(),
                subject: "Hi".into(),
                snippet: String::new(),
                sound: false,
            })
            .unwrap_err();
        assert!(error.to_string().contains("app bundle"), "{error}");
    }

    #[test]
    fn authorization_round_trips_through_the_atomic() {
        for a in [
            NotificationAuthorization::NotDetermined,
            NotificationAuthorization::Authorized,
            NotificationAuthorization::Provisional,
            NotificationAuthorization::Denied,
            NotificationAuthorization::Unavailable,
        ] {
            assert_eq!(decode(encode(a)), a);
        }
        assert_eq!(
            map_status(UNAuthorizationStatus::Authorized),
            NotificationAuthorization::Authorized
        );
        assert_eq!(
            map_status(UNAuthorizationStatus::Denied),
            NotificationAuthorization::Denied
        );
        assert_eq!(
            map_status(UNAuthorizationStatus::NotDetermined),
            NotificationAuthorization::NotDetermined
        );
    }

    #[test]
    fn authorization_changes_are_published_once() {
        let events = Arc::new(EventBus::new());
        let rx = events.subscribe();
        let shared = Shared {
            events,
            authorization: AtomicU8::new(encode(NotificationAuthorization::NotDetermined)),
            available: true,
        };
        shared.set_authorization(NotificationAuthorization::Authorized);
        shared.set_authorization(NotificationAuthorization::Authorized);
        assert_eq!(
            rx.try_recv().unwrap(),
            PlatformEvent::AuthorizationChanged {
                authorization: NotificationAuthorization::Authorized
            }
        );
        assert!(rx.try_recv().is_err());
    }

    /// The request objects can be built without a notification centre.
    #[test]
    fn requests_carry_user_info_that_reads_back() {
        let content = mail_content(&MailNotification {
            account_id: rumomail_core::AccountId(7),
            account_label: "Work".into(),
            thread_id: rumomail_core::ThreadId::new("18c2"),
            message_id: rumomail_core::MessageId::new("18c9"),
            sender: "Grace".into(),
            subject: "Hi".into(),
            snippet: "there".into(),
            sound: true,
        });
        let request = build_request(&content);
        assert_eq!(request.identifier().to_string(), "mail/7/18c9");
        let c = request.content();
        assert_eq!(c.title().to_string(), "Grace");
        assert_eq!(c.subtitle().to_string(), "Work");
        assert_eq!(c.body().to_string(), "Hi\nthere");
        assert_eq!(c.categoryIdentifier().to_string(), CATEGORY_NEW_MAIL);
        assert_eq!(c.threadIdentifier().to_string(), "7/18c2");
        let (account, thread, message) = read_user_info(&c.userInfo());
        assert_eq!(account, Some(7));
        assert_eq!(thread.as_deref(), Some("18c2"));
        assert_eq!(message.as_deref(), Some("18c9"));
        // And the response path maps it back.
        let response = parse_response(
            NotificationAction::MarkRead.identifier(),
            account,
            thread.as_deref(),
            message.as_deref(),
        )
        .unwrap();
        assert_eq!(
            response.thread,
            ThreadKey::new(rumomail_core::AccountId(7), "18c2")
        );
    }

    #[test]
    fn categories_have_the_three_mail_actions() {
        let set = categories();
        assert_eq!(set.count(), 2);
        let mail = set
            .iter()
            .find(|c| c.identifier().to_string() == CATEGORY_NEW_MAIL)
            .unwrap();
        let ids: Vec<String> = mail
            .actions()
            .iter()
            .map(|a| a.identifier().to_string())
            .collect();
        assert_eq!(
            ids,
            NotificationAction::BUTTONS
                .iter()
                .map(|a| a.identifier().to_owned())
                .collect::<Vec<_>>()
        );
    }
}
