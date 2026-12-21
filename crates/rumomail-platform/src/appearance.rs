//! The system appearance the theme follows: dark or light, the user's
//! accent colour, and the accessibility display settings (Reduce
//! Transparency, Increase Contrast, Reduce Motion).
//!
//! [`SystemAppearanceSource`] implements
//! [`AppearanceSource`](rumomail_core::platform::AppearanceSource): the value
//! is cached, re-read when the system announces a change, and each change is
//! published as [`PlatformEvent::AppearanceChanged`].
//!
//! Sources:
//!
//! | Field | Read from | Change announced by |
//! |---|---|---|
//! | `dark` | `AppleInterfaceStyle` in the global defaults domain | distributed `AppleInterfaceThemeChangedNotification` |
//! | `accent` | `NSColor.controlAccentColor`, resolved for the light or dark appearance, as sRGB | distributed `AppleColorPreferencesChangedNotification` |
//! | `reduce_transparency`, `increase_contrast`, `reduce_motion` | `NSWorkspace.accessibilityDisplay…` | `NSWorkspace.accessibilityDisplayOptionsDidChangeNotification` |
//!
//! The global defaults are read rather than `NSApp.effectiveAppearance` so
//! the value is the *system's* setting even when the app forces its own
//! window appearance, and so it can be read before `NSApplication` exists.
//! None of this needs a bundle, an entitlement or a permission.

use parking_lot::Mutex;
use rumomail_core::event::EventBus;
use rumomail_core::platform::{AppearanceSource, PlatformEvent, SystemAppearance};
use std::sync::Arc;

/// `#rrggbb` from sRGB components in `0.0..=1.0` (clamped).
pub fn hex_color(red: f64, green: f64, blue: f64) -> String {
    let byte = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!("#{:02x}{:02x}{:02x}", byte(red), byte(green), byte(blue))
}

struct Shared {
    current: Mutex<SystemAppearance>,
    events: Option<Arc<EventBus<PlatformEvent>>>,
}

impl Shared {
    /// Store `fresh`; publish if it differs from the cached value.
    fn update(&self, fresh: SystemAppearance) -> bool {
        let changed = {
            let mut current = self.current.lock();
            if *current == fresh {
                false
            } else {
                *current = fresh.clone();
                true
            }
        };
        if changed && let Some(events) = &self.events {
            events.publish(PlatformEvent::AppearanceChanged { appearance: fresh });
        }
        changed
    }
}

/// Reads and watches the system appearance. Keep it alive for as long as
/// changes should be reported; dropping it removes the observers.
pub struct SystemAppearanceSource {
    shared: Arc<Shared>,
    #[cfg(target_os = "macos")]
    _observers: imp::Observers,
}

impl std::fmt::Debug for SystemAppearanceSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SystemAppearanceSource")
            .field("current", &*self.shared.current.lock())
            .finish()
    }
}

impl SystemAppearanceSource {
    /// Read the current appearance and start watching. With `events`, every
    /// change is published as `AppearanceChanged` (on the main queue).
    pub fn new(events: Option<Arc<EventBus<PlatformEvent>>>) -> Self {
        let shared = Arc::new(Shared {
            current: Mutex::new(read()),
            events,
        });
        Self {
            #[cfg(target_os = "macos")]
            _observers: imp::observe(shared.clone()),
            shared,
        }
    }

    /// Read the system again now and publish if something changed. The
    /// observers do this on their own; this is for callers that want to be
    /// sure (e.g. after waking from sleep). Returns whether it changed.
    pub fn refresh(&self) -> bool {
        self.shared.update(read())
    }
}

impl AppearanceSource for SystemAppearanceSource {
    fn appearance(&self) -> SystemAppearance {
        self.shared.current.lock().clone()
    }
}

/// One uncached read of the system appearance. Any thread.
pub fn read() -> SystemAppearance {
    #[cfg(target_os = "macos")]
    {
        imp::read()
    }
    #[cfg(not(target_os = "macos"))]
    {
        SystemAppearance::default()
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use crate::main_thread::on_main_after;
    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::{NSObjectProtocol, ProtocolObject};
    use objc2_app_kit::{
        NSAppearance, NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSColor, NSColorSpace,
        NSWorkspace, NSWorkspaceAccessibilityDisplayOptionsDidChangeNotification,
    };
    use objc2_foundation::{
        NSDistributedNotificationCenter, NSNotification, NSNotificationCenter, NSOperationQueue,
        NSString, NSUserDefaults,
    };
    use std::cell::Cell;
    use std::ptr::NonNull;
    use std::time::Duration;

    pub fn read() -> SystemAppearance {
        let dark = NSUserDefaults::standardUserDefaults()
            .stringForKey(&NSString::from_str("AppleInterfaceStyle"))
            .is_some_and(|style| style.to_string().eq_ignore_ascii_case("dark"));
        let workspace = NSWorkspace::sharedWorkspace();
        SystemAppearance {
            dark,
            accent: accent(dark),
            reduce_transparency: workspace.accessibilityDisplayShouldReduceTransparency(),
            increase_contrast: workspace.accessibilityDisplayShouldIncreaseContrast(),
            reduce_motion: workspace.accessibilityDisplayShouldReduceMotion(),
        }
    }

    /// The accent colour as the system draws it in the given appearance
    /// (it is a dynamic colour: slightly different in light and dark).
    fn accent(dark: bool) -> Option<String> {
        // SAFETY: valid static appearance names.
        let name = unsafe {
            if dark {
                NSAppearanceNameDarkAqua
            } else {
                NSAppearanceNameAqua
            }
        };
        let appearance = NSAppearance::appearanceNamed(name)?;
        let out: Cell<Option<(f64, f64, f64)>> = Cell::new(None);
        let block = RcBlock::new(|| {
            let color = NSColor::controlAccentColor();
            if let Some(rgb) = color.colorUsingColorSpace(&NSColorSpace::sRGBColorSpace()) {
                out.set(Some((
                    rgb.redComponent(),
                    rgb.greenComponent(),
                    rgb.blueComponent(),
                )));
            }
        });
        appearance.performAsCurrentDrawingAppearance(&block);
        out.get().map(|(r, g, b)| hex_color(r, g, b))
    }

    type Token = Retained<ProtocolObject<dyn NSObjectProtocol>>;

    pub struct Observers(Vec<(Retained<NSNotificationCenter>, Token)>);
    // SAFETY: notification centres are thread-safe; the tokens are opaque
    // and only passed back to `removeObserver:`.
    unsafe impl Send for Observers {}
    unsafe impl Sync for Observers {}

    impl Drop for Observers {
        fn drop(&mut self) {
            for (center, token) in self.0.drain(..) {
                // SAFETY: the token came from this centre.
                unsafe {
                    let _: () = objc2::msg_send![&*center, removeObserver: &*token];
                }
            }
        }
    }

    pub fn observe(shared: Arc<Shared>) -> Observers {
        let refresh = move || {
            let shared = shared.clone();
            RcBlock::new(move |_: NonNull<NSNotification>| {
                // The defaults database is updated a moment after the
                // notification is posted: read on the next turn, and once
                // more a little later to be safe.
                for delay in [Duration::from_millis(50), Duration::from_millis(600)] {
                    let shared = shared.clone();
                    on_main_after(delay, move |_| {
                        shared.update(read());
                    });
                }
            })
        };
        let main = NSOperationQueue::mainQueue();
        let mut tokens = Vec::new();

        let distributed = NSDistributedNotificationCenter::defaultCenter();
        for name in [
            "AppleInterfaceThemeChangedNotification",
            "AppleColorPreferencesChangedNotification",
        ] {
            // SAFETY: no object filter; the block owns only an `Arc`.
            let token = unsafe {
                distributed.addObserverForName_object_queue_usingBlock(
                    Some(&NSString::from_str(name)),
                    None,
                    Some(&main),
                    &refresh(),
                )
            };
            let center: Retained<NSNotificationCenter> = Retained::into_super(distributed.clone());
            tokens.push((center, token));
        }

        let workspace = NSWorkspace::sharedWorkspace().notificationCenter();
        // SAFETY: valid static notification name; see above for the block.
        let token = unsafe {
            workspace.addObserverForName_object_queue_usingBlock(
                Some(NSWorkspaceAccessibilityDisplayOptionsDidChangeNotification),
                None,
                Some(&main),
                &refresh(),
            )
        };
        tokens.push((workspace, token));
        Observers(tokens)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_colour_formatting() {
        assert_eq!(hex_color(0.0, 0.0, 0.0), "#000000");
        assert_eq!(hex_color(1.0, 1.0, 1.0), "#ffffff");
        assert_eq!(hex_color(0.0, 0.478, 1.0), "#007aff");
        // Extended-range components are clamped.
        assert_eq!(hex_color(1.3, -0.2, 0.5), "#ff0080");
    }

    #[test]
    fn update_publishes_only_real_changes() {
        let events = Arc::new(EventBus::new());
        let rx = events.subscribe();
        let shared = Shared {
            current: Mutex::new(SystemAppearance::default()),
            events: Some(events),
        };
        assert!(!shared.update(SystemAppearance::default()));
        assert!(rx.try_recv().is_err());
        let light = SystemAppearance {
            dark: false,
            accent: Some("#007aff".into()),
            ..SystemAppearance::default()
        };
        assert!(shared.update(light.clone()));
        assert_eq!(
            rx.try_recv().unwrap(),
            PlatformEvent::AppearanceChanged { appearance: light }
        );
    }

    /// The live read works on any thread and outside a bundle, and yields a
    /// well-formed accent colour.
    #[cfg(target_os = "macos")]
    #[test]
    fn live_read_is_well_formed() {
        let appearance = read();
        let accent = appearance
            .accent
            .expect("the accent colour is readable on macOS");
        assert_eq!(accent.len(), 7, "{accent}");
        assert!(accent.starts_with('#'));
        assert!(accent[1..].chars().all(|c| c.is_ascii_hexdigit()));
        // The source starts from the same values.
        let source = SystemAppearanceSource::new(None);
        assert_eq!(source.appearance().dark, appearance.dark);
        assert!(!source.refresh());
    }
}
