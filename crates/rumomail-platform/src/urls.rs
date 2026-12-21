//! `rumomail://` and `mailto:` links arriving from macOS (widget taps, other
//! apps, `open`, and mail links once the user has made RumoMail the default
//! mail app, A3).
//!
//! In the GPUI app the URLs arrive through GPUI's own application delegate:
//! register `cx.on_open_urls(|urls| rumomail_platform::urls::dispatch(&urls, &bus))`.
//! Hosts without such a hook (the demo binary) can use
//! [`install_apple_event_handler`], which registers for the `GetURL` Apple
//! Event directly. Do not use both in one process: the Apple Event handler
//! takes the event away from AppKit's delegate dispatch.
//!
//! Links are untrusted input. Everything goes through the strict parser in
//! `rumomail_core::deeplink`; anything else is dropped without side effects.

use rumomail_core::deeplink::{DeepLink, MAX_LINK_BYTES};
use rumomail_core::event::EventBus;
use rumomail_core::platform::PlatformEvent;

/// At most this many URLs of one open request are looked at.
pub const MAX_URLS_PER_REQUEST: usize = 16;

/// Parse the URLs macOS handed over; valid RumoMail links and `mailto:`
/// links (a pre-filled composer, never a send), in order.
pub fn parse_urls<S: AsRef<str>>(urls: &[S]) -> Vec<DeepLink> {
    urls.iter()
        .take(MAX_URLS_PER_REQUEST)
        .map(AsRef::as_ref)
        .filter(|url| url.len() <= MAX_LINK_BYTES)
        .filter_map(DeepLink::parse_any)
        .collect()
}

/// Parse and publish one [`PlatformEvent::DeepLinkOpened`] per valid link.
/// Returns how many were published.
pub fn dispatch<S: AsRef<str>>(urls: &[S], events: &EventBus<PlatformEvent>) -> usize {
    let links = parse_urls(urls);
    let count = links.len();
    for link in links {
        events.publish(PlatformEvent::DeepLinkOpened { link });
    }
    count
}

/// Links passed on the command line (`rumomail rumomail://thread/...`), e.g. by
/// a launcher. Arguments that are not RumoMail links are ignored.
pub fn links_from_args<I, S>(args: I) -> Vec<DeepLink>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let candidates: Vec<String> = args
        .into_iter()
        .map(|a| a.as_ref().to_owned())
        .filter(|a| {
            let has_prefix = |prefix: &str| {
                a.get(..prefix.len())
                    .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
            };
            // `romail://`: links from before the rename (Romail 0.2.x).
            has_prefix("rumomail://") || has_prefix("romail://") || has_prefix("mailto:")
        })
        .collect();
    parse_urls(&candidates)
}

#[cfg(target_os = "macos")]
pub use apple_event::install_apple_event_handler;

#[cfg(target_os = "macos")]
mod apple_event {
    use super::dispatch;
    use objc2::rc::Retained;
    use objc2::runtime::NSObject;
    use objc2::{AnyThread, DefinedClass, define_class, msg_send, sel};
    use objc2_foundation::{
        NSAppleEventDescriptor, NSAppleEventManager, NSObjectProtocol, NSString,
    };
    use rumomail_core::event::EventBus;
    use rumomail_core::platform::PlatformEvent;
    use std::sync::Arc;

    /// `kInternetEventClass` / `kAEGetURL`: 'GURL'.
    const GURL: u32 = u32::from_be_bytes(*b"GURL");
    /// `keyDirectObject`: '----'.
    const KEY_DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");

    struct Ivars {
        events: Arc<EventBus<PlatformEvent>>,
    }

    define_class!(
        // SAFETY: NSObject has no subclassing requirements; no Drop impl.
        #[unsafe(super(NSObject))]
        #[name = "RumoMailURLHandler"]
        #[ivars = Ivars]
        struct UrlHandler;

        unsafe impl NSObjectProtocol for UrlHandler {}

        impl UrlHandler {
            #[unsafe(method(handleGetURL:withReplyEvent:))]
            fn handle_get_url(
                &self,
                event: &NSAppleEventDescriptor,
                _reply: &NSAppleEventDescriptor,
            ) {
                // SAFETY: documented NSAppleEventDescriptor accessors.
                let direct: Option<Retained<NSAppleEventDescriptor>> =
                    unsafe { msg_send![event, paramDescriptorForKeyword: KEY_DIRECT_OBJECT] };
                let url = direct
                    .and_then(|d| -> Option<Retained<NSString>> {
                        unsafe { msg_send![&*d, stringValue] }
                    })
                    .map(|s| s.to_string());
                if let Some(url) = url {
                    dispatch(&[url], &self.ivars().events);
                }
            }
        }
    );

    /// Register for `rumomail://` opens via the `GetURL` Apple Event. Call on
    /// the main thread before the application finishes launching. The
    /// handler lives for the rest of the process.
    pub fn install_apple_event_handler(events: Arc<EventBus<PlatformEvent>>) {
        let this = UrlHandler::alloc().set_ivars(Ivars { events });
        // SAFETY: plain NSObject initialisation.
        let handler: Retained<UrlHandler> = unsafe { msg_send![super(this), init] };
        // The event manager does not retain its handlers.
        let handler: &UrlHandler = unsafe { &*Retained::into_raw(handler) };
        // SAFETY: the selector exists on the handler with the signature the
        // event manager expects (descriptor, reply descriptor).
        let _: () = unsafe {
            msg_send![
                &*NSAppleEventManager::sharedAppleEventManager(),
                setEventHandler: handler,
                andSelector: sel!(handleGetURL:withReplyEvent:),
                forEventClass: GURL,
                andEventID: GURL,
            ]
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_links_are_published_in_order() {
        let events = EventBus::new();
        let rx = events.subscribe();
        let n = dispatch(
            &[
                "rumomail://thread/ada%40example.com/18c2",
                "https://example.com/",
                "rumomail://compose?to=grace%40example.com&subject=Hi",
                "rumomail://inbox",
            ],
            &events,
        );
        assert_eq!(n, 3);
        assert_eq!(
            rx.try_recv().unwrap(),
            PlatformEvent::DeepLinkOpened {
                link: DeepLink::thread("ada@example.com", "18c2")
            }
        );
        assert!(matches!(
            rx.try_recv().unwrap(),
            PlatformEvent::DeepLinkOpened {
                link: DeepLink::Compose { .. }
            }
        ));
        assert_eq!(
            rx.try_recv().unwrap(),
            PlatformEvent::DeepLinkOpened {
                link: DeepLink::Inbox { account: None }
            }
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn mailto_links_open_a_prefilled_composer_and_hostile_ones_are_dropped() {
        let events = EventBus::new();
        let rx = events.subscribe();
        let n = dispatch(
            &[
                "mailto:grace@example.com?subject=Hi&bcc=ada@example.com",
                "mailto:a@b.co?subject=x%0D%0ABcc:eve@evil.test",
                "mailto:a@b.co?body=%00",
            ],
            &events,
        );
        assert_eq!(n, 1);
        assert_eq!(
            rx.try_recv().unwrap(),
            PlatformEvent::DeepLinkOpened {
                link: DeepLink::Compose {
                    account: None,
                    to: "grace@example.com".into(),
                    cc: String::new(),
                    bcc: "ada@example.com".into(),
                    subject: "Hi".into(),
                    body: String::new(),
                }
            }
        );
        assert!(rx.try_recv().is_err());
        assert_eq!(
            links_from_args(["--demo", "mailto:a@b.co", "https://x.y"]).len(),
            1
        );
    }

    #[test]
    fn hostile_links_are_dropped() {
        let events = EventBus::new();
        let rx = events.subscribe();
        let huge = format!("rumomail://compose?body={}", "a".repeat(MAX_LINK_BYTES));
        let n = dispatch(
            &[
                "rumomail://send?to=x@example.com",
                "rumomail://thread/not-an-email/1",
                "rumomail://thread/a%40b.co/..%2F..%2Fetc",
                "rumomail://thread/a%40b.co/id%00",
                "rumomail:thread/a%40b.co/1",
                "javascript:alert(1)",
                "file:///etc/passwd",
                "",
                huge.as_str(),
            ],
            &events,
        );
        // Whatever the strict parser accepts is navigation only; none of the
        // above may yield anything but (at most) a thread link with a
        // harmless id.
        while let Ok(event) = rx.try_recv() {
            match event {
                PlatformEvent::DeepLinkOpened {
                    link: DeepLink::Thread { thread_id, .. },
                } => assert!(!thread_id.chars().any(char::is_control), "{thread_id:?}"),
                other => panic!("unexpected event {other:?}"),
            }
        }
        assert!(n <= 1, "{n}");
    }

    #[test]
    fn floods_are_capped() {
        let urls: Vec<String> = (0..100).map(|_| "rumomail://inbox".to_owned()).collect();
        assert_eq!(parse_urls(&urls).len(), MAX_URLS_PER_REQUEST);
    }

    #[test]
    fn command_line_links() {
        let links = links_from_args(["--demo", "RUMOMAIL://inbox", "rumomail://nope", "x"]);
        assert_eq!(links, vec![DeepLink::Inbox { account: None }]);
        let legacy = links_from_args(["romail://inbox"]);
        assert_eq!(legacy, vec![DeepLink::Inbox { account: None }]);
        assert!(links_from_args(Vec::<String>::new()).is_empty());
    }
}
