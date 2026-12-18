//! The system clipboard (`NSPasteboard`).
//!
//! One-time codes are written **concealed**: besides the plain-text type the
//! pasteboard item carries the `org.nspasteboard.ConcealedType` and
//! `org.nspasteboard.TransientType` markers (<http://nspasteboard.org>), which
//! clipboard managers honour by not recording the item. The optional
//! auto-clear only clears what Romail itself wrote: it compares
//! `NSPasteboard.changeCount` and never reads the clipboard's contents (which
//! would trigger the pasteboard privacy alert on recent macOS versions).

use romail_core::error::{Error, Result};
use romail_core::event::EventBus;
use romail_core::platform::{Clipboard, ClipboardToken, PlatformEvent};
use std::sync::Arc;
use std::time::Duration;

/// Marker type: the item is a secret; clipboard managers must not store it.
pub const CONCEALED_TYPE: &str = "org.nspasteboard.ConcealedType";
/// Marker type: the item is short-lived; clipboard managers must not store it.
pub const TRANSIENT_TYPE: &str = "org.nspasteboard.TransientType";

/// [`Clipboard`] on an `NSPasteboard`.
#[derive(Clone, Debug)]
pub struct Pasteboard {
    /// `None` = the general (system) pasteboard.
    name: Option<String>,
}

impl Pasteboard {
    /// The system clipboard.
    pub fn general() -> Self {
        Self { name: None }
    }

    /// A private, uniquely named pasteboard: behaves like the clipboard but
    /// is invisible to the user and other apps. For tests and demos that
    /// must not clobber the real clipboard.
    pub fn private() -> Self {
        Self {
            name: Some(imp::unique_name()),
        }
    }

    /// The plain-text content, if any. **Only for private pasteboards in
    /// tests**: reading the general pasteboard prompts the user on recent
    /// macOS versions and Romail never needs to.
    pub fn read_text(&self) -> Option<String> {
        imp::read_text(self.name.as_deref())
    }

    /// The type identifiers currently on the pasteboard.
    pub fn types(&self) -> Vec<String> {
        imp::types(self.name.as_deref())
    }

    /// Release a private pasteboard's resources in the pasteboard server.
    pub fn release(&self) {
        if let Some(name) = &self.name {
            imp::release(name);
        }
    }
}

impl Clipboard for Pasteboard {
    fn copy_concealed(&self, text: &str) -> Result<ClipboardToken> {
        imp::write(self.name.as_deref(), text, true)
    }

    fn copy_text(&self, text: &str) -> Result<ClipboardToken> {
        imp::write(self.name.as_deref(), text, false)
    }

    fn clear_if_unchanged(&self, token: ClipboardToken) -> Result<bool> {
        imp::clear_if_unchanged(self.name.as_deref(), token)
    }
}

/// Clear the clipboard after `delay` if it still holds what `token` wrote,
/// then publish [`PlatformEvent::ClipboardAutoClear`]. Returns immediately;
/// the wait happens on a short-lived background thread.
///
/// Dropping the returned [`AutoClear`] does not cancel it; call
/// [`AutoClear::cancel`] to do so (e.g. when the app quits or the user turns
/// the setting off).
pub fn auto_clear(
    clipboard: Arc<dyn Clipboard>,
    token: ClipboardToken,
    delay: Duration,
    events: Option<Arc<EventBus<PlatformEvent>>>,
) -> AutoClear {
    let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = cancelled.clone();
    let spawned = std::thread::Builder::new()
        .name("romail-clipboard-clear".into())
        .spawn(move || {
            // Sleep in slices so a cancel does not keep the thread around
            // for the whole delay.
            let deadline = std::time::Instant::now() + delay;
            loop {
                if flag.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                let now = std::time::Instant::now();
                if now >= deadline {
                    break;
                }
                std::thread::sleep((deadline - now).min(Duration::from_millis(200)));
            }
            let cleared = clipboard.clear_if_unchanged(token).unwrap_or(false);
            if let Some(events) = events {
                events.publish(PlatformEvent::ClipboardAutoClear { cleared });
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "could not start the clipboard auto-clear timer");
    }
    AutoClear { cancelled }
}

/// Handle to a pending auto-clear.
#[derive(Clone, Debug)]
pub struct AutoClear {
    cancelled: Arc<std::sync::atomic::AtomicBool>,
}

impl AutoClear {
    /// Leave the clipboard alone after all.
    pub fn cancel(&self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use objc2::rc::Retained;
    use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString};
    use objc2_foundation::NSString;

    fn pasteboard(name: Option<&str>) -> Retained<NSPasteboard> {
        match name {
            None => NSPasteboard::generalPasteboard(),
            Some(name) => NSPasteboard::pasteboardWithName(&NSString::from_str(name)),
        }
    }

    pub fn unique_name() -> String {
        NSPasteboard::pasteboardWithUniqueName().name().to_string()
    }

    pub fn release(name: &str) {
        // SAFETY: `-[NSPasteboard releaseGlobally]` takes no arguments and
        // returns nothing.
        let _: () = unsafe { objc2::msg_send![&*pasteboard(Some(name)), releaseGlobally] };
    }

    pub fn write(name: Option<&str>, text: &str, concealed: bool) -> Result<ClipboardToken> {
        let pb = pasteboard(name);
        pb.clearContents();
        // SAFETY: the constant is a valid static NSString.
        let string_type = unsafe { NSPasteboardTypeString };
        if !pb.setString_forType(&NSString::from_str(text), string_type) {
            return Err(Error::Io("the pasteboard refused the text".into()));
        }
        if concealed {
            // The markers carry no data; their presence is the signal.
            let empty = NSString::new();
            for marker in [CONCEALED_TYPE, TRANSIENT_TYPE] {
                if !pb.setString_forType(&empty, &NSString::from_str(marker)) {
                    // Without the markers the secret would be recorded by
                    // clipboard managers: take it back rather than leave it.
                    pb.clearContents();
                    return Err(Error::Io(
                        "the pasteboard refused the concealed marker".into(),
                    ));
                }
            }
        }
        Ok(ClipboardToken(pb.changeCount() as i64))
    }

    pub fn clear_if_unchanged(name: Option<&str>, token: ClipboardToken) -> Result<bool> {
        let pb = pasteboard(name);
        if pb.changeCount() as i64 != token.0 {
            return Ok(false);
        }
        pb.clearContents();
        Ok(true)
    }

    pub fn read_text(name: Option<&str>) -> Option<String> {
        // SAFETY: the constant is a valid static NSString.
        let string_type = unsafe { NSPasteboardTypeString };
        pasteboard(name)
            .stringForType(string_type)
            .map(|s| s.to_string())
    }

    pub fn types(name: Option<&str>) -> Vec<String> {
        pasteboard(name)
            .types()
            .map(|types| types.iter().map(|t| t.to_string()).collect())
            .unwrap_or_default()
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use super::*;

    fn unsupported<T>() -> Result<T> {
        Err(Error::Io(
            "the clipboard is only implemented on macOS".into(),
        ))
    }
    pub fn unique_name() -> String {
        String::new()
    }
    pub fn release(_: &str) {}
    pub fn write(_: Option<&str>, _: &str, _: bool) -> Result<ClipboardToken> {
        unsupported()
    }
    pub fn clear_if_unchanged(_: Option<&str>, _: ClipboardToken) -> Result<bool> {
        unsupported()
    }
    pub fn read_text(_: Option<&str>) -> Option<String> {
        None
    }
    pub fn types(_: Option<&str>) -> Vec<String> {
        Vec::new()
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    /// Runs against a private pasteboard so the user's clipboard is left
    /// alone; the code path is the same as for the general pasteboard.
    #[test]
    fn concealed_copy_carries_the_marker_types() {
        let pb = Pasteboard::private();
        let token = pb.copy_concealed("493817").unwrap();
        assert_eq!(pb.read_text().as_deref(), Some("493817"));
        let types = pb.types();
        assert!(types.iter().any(|t| t == CONCEALED_TYPE), "{types:?}");
        assert!(types.iter().any(|t| t == TRANSIENT_TYPE), "{types:?}");
        assert!(
            types.iter().any(|t| t == "public.utf8-plain-text"),
            "{types:?}"
        );
        // Nothing else was copied since: the clear goes through.
        assert!(pb.clear_if_unchanged(token).unwrap());
        assert_eq!(pb.read_text(), None);
        pb.release();
    }

    #[test]
    fn plain_copy_has_no_markers() {
        let pb = Pasteboard::private();
        pb.copy_text("https://example.com").unwrap();
        assert_eq!(pb.read_text().as_deref(), Some("https://example.com"));
        let types = pb.types();
        assert!(!types.iter().any(|t| t == CONCEALED_TYPE), "{types:?}");
        assert!(!types.iter().any(|t| t == TRANSIENT_TYPE), "{types:?}");
        pb.release();
    }

    #[test]
    fn clear_is_skipped_when_something_else_was_copied() {
        let pb = Pasteboard::private();
        let code = pb.copy_concealed("493817").unwrap();
        let other = pb.copy_text("something the user copied").unwrap();
        assert_ne!(code, other);
        assert!(!pb.clear_if_unchanged(code).unwrap());
        assert_eq!(pb.read_text().as_deref(), Some("something the user copied"));
        // A second concealed copy replaces the first one entirely.
        let again = pb.copy_concealed("111222").unwrap();
        assert!(!pb.clear_if_unchanged(other).unwrap());
        assert!(pb.clear_if_unchanged(again).unwrap());
        assert!(pb.types().is_empty(), "{:?}", pb.types());
        pb.release();
    }

    #[test]
    fn auto_clear_clears_and_reports() {
        let pb = Pasteboard::private();
        let events = Arc::new(EventBus::new());
        let rx = events.subscribe();
        let token = pb.copy_concealed("493817").unwrap();
        auto_clear(
            Arc::new(pb.clone()),
            token,
            Duration::from_millis(50),
            Some(events.clone()),
        );
        assert_eq!(
            rx.recv_blocking().unwrap(),
            PlatformEvent::ClipboardAutoClear { cleared: true }
        );
        assert_eq!(pb.read_text(), None);

        // The user copied something else in the meantime: left alone.
        let token = pb.copy_concealed("493817").unwrap();
        pb.copy_text("mine").unwrap();
        auto_clear(
            Arc::new(pb.clone()),
            token,
            Duration::from_millis(50),
            Some(events.clone()),
        );
        assert_eq!(
            rx.recv_blocking().unwrap(),
            PlatformEvent::ClipboardAutoClear { cleared: false }
        );
        assert_eq!(pb.read_text().as_deref(), Some("mine"));

        // Cancelled: nothing happens, nothing is reported.
        let token = pb.copy_concealed("777888").unwrap();
        let pending = auto_clear(
            Arc::new(pb.clone()),
            token,
            Duration::from_millis(100),
            Some(events),
        );
        pending.cancel();
        std::thread::sleep(Duration::from_millis(400));
        assert!(rx.try_recv().is_err());
        assert_eq!(pb.read_text().as_deref(), Some("777888"));
        pb.release();
    }
}
