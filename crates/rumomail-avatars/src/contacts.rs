//! macOS Contacts as a picture source: the card image of an address, and
//! the user's own "me" card (for app-password accounts, which have no
//! profile photo).
//!
//! Safety rails:
//! * Only in an app bundle whose Info.plist has `NSContactsUsageDescription`
//!   (macOS terminates a process that touches Contacts without one), so
//!   `cargo test` and unbundled runs never reach CNContactStore.
//! * The system permission prompt is shown at most once, the first time a
//!   picture is needed; a denial is final (Settings > Privacy brings it
//!   back) and the source then answers "no picture".
//! * Called only on the resolver thread; nothing here runs on the UI
//!   thread.

use crate::sources::ContactsSource;
use rumomail_core::Result;

/// The system Contacts store.
#[derive(Debug, Default)]
pub struct SystemContacts {
    #[cfg(target_os = "macos")]
    state: parking_lot::Mutex<Option<bool>>,
}

impl SystemContacts {
    pub fn new() -> SystemContacts {
        SystemContacts::default()
    }
}

/// `true` when the running bundle declares why it reads Contacts (without
/// it, touching CNContactStore terminates the process).
pub fn usage_description_present() -> bool {
    #[cfg(target_os = "macos")]
    {
        imp::usage_description_present()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

impl ContactsSource for SystemContacts {
    fn picture(&self, email: &str) -> Result<Option<Vec<u8>>> {
        #[cfg(target_os = "macos")]
        {
            if !self.allowed() {
                return Ok(None);
            }
            Ok(imp::picture_for(email))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = email;
            Ok(None)
        }
    }

    fn me_picture(&self) -> Result<Option<Vec<u8>>> {
        #[cfg(target_os = "macos")]
        {
            if !self.allowed() {
                return Ok(None);
            }
            Ok(imp::me_picture())
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(None)
        }
    }
}

#[cfg(target_os = "macos")]
impl SystemContacts {
    /// Authorised (asking once if undetermined). Cached for the session.
    fn allowed(&self) -> bool {
        let mut state = self.state.lock();
        if let Some(known) = *state {
            return known;
        }
        let allowed = imp::usage_description_present() && imp::authorize();
        *state = Some(allowed);
        allowed
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    use objc2::{ClassType, msg_send};
    use objc2_foundation::{NSArray, NSData, NSString};
    use std::ptr;
    use std::time::Duration;

    #[link(name = "Contacts", kind = "framework")]
    unsafe extern "C" {
        static CNContactThumbnailImageDataKey: &'static NSString;
        static CNContactImageDataAvailableKey: &'static NSString;
    }

    const ENTITY_CONTACTS: isize = 0;
    const STATUS_NOT_DETERMINED: isize = 0;
    const STATUS_AUTHORIZED: isize = 3;
    const STATUS_LIMITED: isize = 4;

    fn store_class() -> Option<&'static AnyClass> {
        AnyClass::get(c"CNContactStore")
    }

    pub fn usage_description_present() -> bool {
        let bundle_class = objc2_foundation::NSBundle::class();
        // SAFETY: standard NSBundle API; returns nil or an object.
        unsafe {
            let bundle: Option<Retained<AnyObject>> = msg_send![bundle_class, mainBundle];
            let Some(bundle) = bundle else { return false };
            let key = NSString::from_str("NSContactsUsageDescription");
            let value: Option<Retained<AnyObject>> =
                msg_send![&*bundle, objectForInfoDictionaryKey: &*key];
            value.is_some()
        }
    }

    /// Current status; asks the user (once, blocking this background thread
    /// for at most two minutes) when undetermined.
    pub fn authorize() -> bool {
        let Some(class) = store_class() else {
            return false;
        };
        // SAFETY: class method with an NSInteger argument and result.
        let status: isize =
            unsafe { msg_send![class, authorizationStatusForEntityType: ENTITY_CONTACTS] };
        match status {
            STATUS_AUTHORIZED | STATUS_LIMITED => true,
            STATUS_NOT_DETERMINED => {
                let (tx, rx) = std::sync::mpsc::channel::<bool>();
                let block = RcBlock::new(move |granted: Bool, _error: *mut AnyObject| {
                    let _ = tx.send(granted.as_bool());
                });
                // SAFETY: the store is retained for the call; the completion
                // block is copied by the framework and called once on an
                // arbitrary queue.
                unsafe {
                    let store: Retained<AnyObject> = msg_send![class, new];
                    let _: () = msg_send![
                        &*store,
                        requestAccessForEntityType: ENTITY_CONTACTS,
                        completionHandler: &*block
                    ];
                }
                rx.recv_timeout(Duration::from_secs(120)).unwrap_or(false)
            }
            _ => false,
        }
    }

    fn keys() -> Retained<NSArray<NSString>> {
        // SAFETY: framework constants, valid for the process lifetime.
        unsafe {
            NSArray::from_slice(&[
                CNContactThumbnailImageDataKey,
                CNContactImageDataAvailableKey,
            ])
        }
    }

    fn thumbnail(contact: &AnyObject) -> Option<Vec<u8>> {
        // SAFETY: the key was fetched, so the property is readable.
        unsafe {
            let data: Option<Retained<NSData>> = msg_send![contact, thumbnailImageData];
            data.map(|d| d.to_vec()).filter(|v| !v.is_empty())
        }
    }

    pub fn picture_for(email: &str) -> Option<Vec<u8>> {
        let store_class = store_class()?;
        let contact_class = AnyClass::get(c"CNContact")?;
        let address = NSString::from_str(email);
        // SAFETY: documented Contacts API; every object is retained across
        // its use and nil results are handled.
        unsafe {
            let store: Retained<AnyObject> = msg_send![store_class, new];
            let predicate: Option<Retained<AnyObject>> =
                msg_send![contact_class, predicateForContactsMatchingEmailAddress: &*address];
            let predicate = predicate?;
            let keys = keys();
            let contacts: Option<Retained<NSArray<AnyObject>>> = msg_send![
                &*store,
                unifiedContactsMatchingPredicate: &*predicate,
                keysToFetch: &*keys,
                error: ptr::null_mut::<*mut AnyObject>()
            ];
            contacts?.iter().find_map(|c| thumbnail(&c))
        }
    }

    pub fn me_picture() -> Option<Vec<u8>> {
        let store_class = store_class()?;
        // SAFETY: as above; `unifiedMeContactWithKeysToFetch:error:` is
        // macOS-only and returns nil when there is no "me" card.
        unsafe {
            let store: Retained<AnyObject> = msg_send![store_class, new];
            let keys = keys();
            let me: Option<Retained<AnyObject>> = msg_send![
                &*store,
                unifiedMeContactWithKeysToFetch: &*keys,
                error: ptr::null_mut::<*mut AnyObject>()
            ];
            let me = me?;
            thumbnail(&me)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unbundled_processes_never_touch_contacts() {
        // `cargo test` runs without an Info.plist usage string: the source
        // must answer "no picture" without reaching CNContactStore (which
        // would terminate the process).
        assert!(!usage_description_present());
        let contacts = SystemContacts::new();
        assert_eq!(contacts.picture("ada@example.com").unwrap(), None);
        assert_eq!(contacts.me_picture().unwrap(), None);
    }
}
