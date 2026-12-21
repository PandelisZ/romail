//! The AppKit side of the notch popup.
//!
//! One panel per process, created lazily on the main thread and reused. All
//! state lives in a main-thread `thread_local`; the public [`NotchPanel`]
//! handle is `Send + Sync` and only posts work to the main queue.
//!
//! Look: on a notched display the popup is a pure black shape that merges
//! with the camera housing (it must stay black). Everywhere else it is a
//! floating **glass pill**: a real behind-window `NSVisualEffectView` (dark
//! HUD material, masked to the pill) under a smoke tint and a light hairline
//! edge, matching the app's floating panels. The system replaces
//! the blur with a solid fill under Reduce Transparency by itself.
//!
//! Focus: the window is a borderless `NSPanel` with the non-activating style
//! whose subclass answers `canBecomeKeyWindow`/`canBecomeMainWindow` with
//! `NO`, shown with `orderFrontRegardless` (never `makeKey…`). Clicking it
//! therefore neither activates RumoMail nor moves keyboard focus away from the
//! app the user is typing in — which is the point: they are about to paste
//! the code there.

use super::layout::{
    self, CLOSE_MS, Layout, NOTCH_EAR_RADIUS, OPEN_MS, Rect, ScreenMetrics, clamp_duration_ms,
};
use super::{Body, Glyph, Presentation, STATUS_COPIED, presentation};
use crate::main_thread::{on_main, on_main_after};
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send};
use objc2_app_kit::{
    NSAnimationContext, NSAppearance, NSAppearanceCustomization, NSAppearanceNameVibrantDark,
    NSAutoresizingMaskOptions, NSBackingStoreType, NSBezierPath, NSColor, NSEvent, NSFont,
    NSFontWeightMedium, NSFontWeightRegular, NSFontWeightSemibold, NSImage, NSImageResizingMode,
    NSImageScaling, NSImageSymbolConfiguration, NSImageView, NSLineBreakMode,
    NSMainMenuWindowLevel, NSPanel, NSScreen, NSTextAlignment, NSTextField, NSView,
    NSVisualEffectBlendingMode, NSVisualEffectMaterial, NSVisualEffectState, NSVisualEffectView,
    NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{NSEdgeInsets, NSNumber, NSPoint, NSRect, NSSize, NSString};
use objc2_quartz_core::CAMediaTimingFunction;
use rumomail_core::error::Result;
use rumomail_core::event::EventBus;
use rumomail_core::platform::{
    Clipboard, NotchContent, NotchInteraction, NotchPresenter, NotchRequest, PlatformEvent,
};
use std::cell::{Cell, RefCell};
use std::ptr::NonNull;
use std::sync::Arc;
use std::time::Duration;

/// Where the popup may appear.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Placement {
    /// The notch of the built-in display if there is one, else the pill.
    #[default]
    Auto,
    /// Always the pill under the menu bar (also on a notched display).
    /// For checking the fallback on a MacBook.
    ForcePill,
}

/// [`NotchPresenter`] backed by an `NSPanel`. Cheap to clone; all handles
/// drive the same panel.
///
/// Emits [`PlatformEvent::NotchInteracted`] when the user clicks the popup
/// or it times out. (`NotchShown` is the integration pipeline's to emit.)
/// If a clipboard is attached with [`NotchPanel::with_clipboard`], clicking
/// the code copies it again (concealed) before the event is published.
///
/// Needs a running `NSApplication` main loop (GPUI provides one). `show`
/// returns immediately; the panel appears on the next turn of the main loop.
#[derive(Clone)]
pub struct NotchPanel {
    events: Arc<EventBus<PlatformEvent>>,
    clipboard: Option<Arc<dyn Clipboard>>,
    placement: Placement,
}

impl NotchPanel {
    pub fn new(events: Arc<EventBus<PlatformEvent>>) -> Self {
        Self {
            events,
            clipboard: None,
            placement: Placement::Auto,
        }
    }

    /// Copy the code again when the user clicks it.
    pub fn with_clipboard(mut self, clipboard: Arc<dyn Clipboard>) -> Self {
        self.clipboard = Some(clipboard);
        self
    }

    pub fn with_placement(mut self, placement: Placement) -> Self {
        self.placement = placement;
        self
    }
}

impl NotchPresenter for NotchPanel {
    fn show(&self, request: &NotchRequest) -> Result<()> {
        let request = request.clone();
        let events = self.events.clone();
        let clipboard = self.clipboard.clone();
        let placement = self.placement;
        on_main(move |mtm| show(mtm, request, events, clipboard, placement));
        Ok(())
    }

    fn dismiss(&self) {
        on_main(|_| dismiss(None));
    }
}

// ---------------------------------------------------------------------------
// Screens
// ---------------------------------------------------------------------------

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGDisplayIsBuiltin(display: u32) -> u32;
}

fn rect_from(r: NSRect) -> Rect {
    Rect::new(r.origin.x, r.origin.y, r.size.width, r.size.height)
}

fn ns_rect(r: Rect) -> NSRect {
    NSRect::new(NSPoint::new(r.x, r.y), NSSize::new(r.width, r.height))
}

/// Metrics of every attached screen, main screen first.
pub fn screen_metrics(mtm: MainThreadMarker) -> Vec<ScreenMetrics> {
    NSScreen::screens(mtm)
        .iter()
        .map(|screen| {
            let non_empty = |r: NSRect| {
                let r = rect_from(r);
                (!r.is_empty()).then_some(r)
            };
            let number: Option<Retained<AnyObject>> = unsafe {
                // SAFETY: `deviceDescription` is an NSDictionary; the value
                // for NSScreenNumber is an NSNumber (checked below).
                msg_send![&*screen.deviceDescription(), objectForKey: &*NSString::from_str("NSScreenNumber")]
            };
            let built_in = number
                .and_then(|n| n.downcast_ref::<NSNumber>().map(|n| n.as_u32()))
                // SAFETY: plain query by display id.
                .is_some_and(|id| unsafe { CGDisplayIsBuiltin(id) } != 0);
            ScreenMetrics {
                frame: rect_from(screen.frame()),
                visible_frame: rect_from(screen.visibleFrame()),
                safe_area_top: screen.safeAreaInsets().top,
                auxiliary_top_left: non_empty(screen.auxiliaryTopLeftArea()),
                auxiliary_top_right: non_empty(screen.auxiliaryTopRightArea()),
                built_in,
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// The window and view classes
// ---------------------------------------------------------------------------

define_class!(
    // SAFETY: NSPanel may be subclassed; the overrides below do not break
    // its invariants. No Drop impl, no ivars.
    #[unsafe(super(NSPanel, objc2_app_kit::NSWindow, objc2_app_kit::NSResponder, objc2::runtime::NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RumoMailNotchPanel"]
    struct NotchWindow;

    impl NotchWindow {
        /// Never key: keyboard focus stays where the user is typing.
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key_window(&self) -> bool {
            false
        }

        #[unsafe(method(canBecomeMainWindow))]
        fn can_become_main_window(&self) -> bool {
            false
        }

        /// AppKit keeps windows below the menu bar; this one belongs in it.
        #[unsafe(method(constrainFrameRect:toScreen:))]
        fn constrain_frame_rect(&self, frame: NSRect, _screen: Option<&NSScreen>) -> NSRect {
            frame
        }
    }
);

/// What a [`NotchView`] draws.
#[derive(Clone, Copy, Debug)]
enum Role {
    /// The root: the black shape hanging from the notch, or (`notch: false`)
    /// nothing of its own, because the pill is the glass backdrop plus a
    /// [`Role::Tint`] view above it.
    Shape { notch: bool, corner: f64 },
    /// The pill's smoke tint and hairline edge, over the backdrop.
    Tint { corner: f64 },
    /// The content container: draws the coloured glyph tile.
    Content { tile: NSRect, accent: (u8, u8, u8) },
}

struct ViewIvars {
    role: Cell<Role>,
}

define_class!(
    // SAFETY: NSView may be subclassed; overrides follow AppKit's contracts.
    // No Drop impl.
    #[unsafe(super(NSView, objc2_app_kit::NSResponder, objc2::runtime::NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RumoMailNotchView"]
    #[ivars = ViewIvars]
    struct NotchView;

    impl NotchView {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            let bounds = self.bounds();
            match self.ivars().role.get() {
                Role::Shape { notch: true, corner } => draw_notch_shape(bounds, corner),
                Role::Shape { notch: false, .. } => {}
                Role::Tint { corner } => draw_pill_shape(bounds, corner),
                Role::Content { tile, accent } => draw_tile(tile, accent),
            }
        }

        /// The shape view takes every click itself (labels and images are
        /// decoration), so `mouseDown:` below sees them all.
        #[unsafe(method(hitTest:))]
        fn hit_test(&self, point: NSPoint) -> *mut NSView {
            // SAFETY: reading the superview on the main thread.
            let inside = match unsafe { self.superview() } {
                Some(superview) => {
                    let local = self.convertPoint_fromView(point, Some(&superview));
                    self.mouse_inRect(local, self.bounds())
                }
                None => self.mouse_inRect(point, self.bounds()),
            };
            if inside && matches!(self.ivars().role.get(), Role::Shape { .. }) {
                let this: &NSView = self;
                this as *const NSView as *mut NSView
            } else {
                std::ptr::null_mut()
            }
        }

        /// Clicks count even though the panel is never key or active.
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let point = self.convertPoint_fromView(event.locationInWindow(), None);
            handle_click(point, self.bounds());
        }

        /// Keep the content bottom-centred while the window grows and
        /// shrinks, so it appears to slide out from under the notch.
        #[unsafe(method(resizeSubviewsWithOldSize:))]
        fn resize_subviews(&self, _old: NSSize) {
            if !matches!(self.ivars().role.get(), Role::Shape { .. }) {
                return;
            }
            let bounds = self.bounds();
            for subview in self.subviews().iter() {
                // The pill's backdrop and tint fill the shape; only the
                // content keeps its size and stays bottom-centred.
                if subview
                    .autoresizingMask()
                    .contains(NSAutoresizingMaskOptions::ViewWidthSizable)
                {
                    subview.setFrame(bounds);
                    continue;
                }
                let mut frame = subview.frame();
                frame.origin.x = ((bounds.size.width - frame.size.width) / 2.0).round();
                frame.origin.y = 0.0;
                subview.setFrame(frame);
            }
        }
    }
);

impl NotchView {
    fn new(mtm: MainThreadMarker, frame: NSRect, role: Role) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ViewIvars {
            role: Cell::new(role),
        });
        // SAFETY: NSView's designated initialiser.
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }
}

fn rgba(r: f64, g: f64, b: f64, a: f64) -> Retained<NSColor> {
    NSColor::colorWithSRGBRed_green_blue_alpha(r, g, b, a)
}

fn white(alpha: f64) -> Retained<NSColor> {
    rgba(1.0, 1.0, 1.0, alpha)
}

/// The shape that hangs from the notch: flush with the top edge, concave
/// "ears" where it meets the menu bar, rounded bottom corners. Pure black,
/// so it is indistinguishable from the camera housing.
fn draw_notch_shape(bounds: NSRect, corner: f64) {
    let (w, h) = (bounds.size.width, bounds.size.height);
    let ear = NOTCH_EAR_RADIUS.min(w / 4.0).min(h / 2.0);
    let r = corner
        .min((h - ear).max(0.0))
        .min((w - 2.0 * ear) / 2.0)
        .max(0.0);
    let p = NSPoint::new;
    let path = NSBezierPath::bezierPath();
    path.moveToPoint(p(0.0, h));
    // Left ear: tangent to the top edge and to the left side.
    path.appendBezierPathWithArcFromPoint_toPoint_radius(p(ear, h), p(ear, h - ear), ear);
    path.lineToPoint(p(ear, r));
    path.appendBezierPathWithArcFromPoint_toPoint_radius(p(ear, 0.0), p(ear + r, 0.0), r);
    path.lineToPoint(p(w - ear - r, 0.0));
    path.appendBezierPathWithArcFromPoint_toPoint_radius(p(w - ear, 0.0), p(w - ear, r), r);
    path.lineToPoint(p(w - ear, h - ear));
    path.appendBezierPathWithArcFromPoint_toPoint_radius(p(w - ear, h), p(w, h), ear);
    path.closePath();
    rgba(0.0, 0.0, 0.0, 1.0).setFill();
    path.fill();
}

/// What the free-floating pill paints over its glass backdrop: a neutral
/// smoke tint (so white text keeps its contrast over a bright desktop) and
/// a light hairline edge.
fn draw_pill_shape(bounds: NSRect, corner: f64) {
    let (w, h) = (bounds.size.width, bounds.size.height);
    let r = corner.min(h / 2.0).min(w / 2.0).max(0.0);
    let whole = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(bounds, r, r);
    rgba(0.07, 0.07, 0.075, PILL_TINT_ALPHA).setFill();
    whole.fill();

    // One light hairline all round: the edge of the glass.
    let inset = NSRect::new(
        NSPoint::new(0.5, 0.5),
        NSSize::new((w - 1.0).max(0.0), (h - 1.0).max(0.0)),
    );
    let ri = (r - 0.5).max(0.0);
    let edge = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(inset, ri, ri);
    edge.setLineWidth(1.0);
    white(0.20).setStroke();
    edge.stroke();
}

/// Opacity of the smoke tint over the pill's blur. With the dark HUD
/// material under it, white text stays well above 4.5:1 over a white
/// desktop.
const PILL_TINT_ALPHA: f64 = 0.60;

/// The glass under the pill: a behind-window blur in the dark HUD material,
/// always active (the panel is never key) and always dark, whatever the
/// system appearance, like the black notch it stands in for.
fn make_backdrop(mtm: MainThreadMarker, frame: NSRect) -> Retained<NSVisualEffectView> {
    let view = NSVisualEffectView::initWithFrame(NSVisualEffectView::alloc(mtm), frame);
    view.setMaterial(NSVisualEffectMaterial::HUDWindow);
    view.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
    view.setState(NSVisualEffectState::Active);
    // SAFETY: reading an AppKit constant.
    let dark = NSAppearance::appearanceNamed(unsafe { NSAppearanceNameVibrantDark });
    view.setAppearance(dark.as_deref());
    view.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );
    view.setHidden(true);
    view
}

/// A stretchable rounded-rectangle mask for the backdrop: the supported way
/// to give a behind-window effect view round corners (a layer corner radius
/// does not clip the blur).
fn pill_mask(corner: f64) -> Retained<NSImage> {
    let r = corner.max(1.0);
    let side = 2.0 * r + 1.0;
    let draw = RcBlock::new(move |rect: NSRect| -> objc2::runtime::Bool {
        let path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(rect, r, r);
        NSColor::blackColor().setFill();
        path.fill();
        objc2::runtime::Bool::YES
    });
    let image =
        NSImage::imageWithSize_flipped_drawingHandler(NSSize::new(side, side), false, &draw);
    image.setCapInsets(NSEdgeInsets {
        top: r,
        left: r,
        bottom: r,
        right: r,
    });
    image.setResizingMode(NSImageResizingMode::Stretch);
    image
}

/// The rounded tile behind the glyph, in the account's colour.
fn draw_tile(tile: NSRect, accent: (u8, u8, u8)) {
    let path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(tile, 10.0, 10.0);
    rgba(
        f64::from(accent.0) / 255.0,
        f64::from(accent.1) / 255.0,
        f64::from(accent.2) / 255.0,
        1.0,
    )
    .setFill();
    path.fill();
    // A soft top highlight gives the flat colour some depth.
    let top = NSRect::new(
        NSPoint::new(tile.origin.x, tile.origin.y + tile.size.height / 2.0),
        NSSize::new(tile.size.width, tile.size.height / 2.0),
    );
    let highlight = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(top, 10.0, 10.0);
    white(0.07).setFill();
    highlight.fill();
}

// ---------------------------------------------------------------------------
// Controller (main thread only)
// ---------------------------------------------------------------------------

struct Current {
    request: NotchRequest,
    layout: Layout,
    /// Clickable area of the code, in content coordinates.
    code_rect: Option<NSRect>,
    content_size: NSSize,
    status: Option<(Retained<NSTextField>, Retained<NSImageView>)>,
    events: Arc<EventBus<PlatformEvent>>,
    clipboard: Option<Arc<dyn Clipboard>>,
}

struct Controller {
    panel: Retained<NotchWindow>,
    root: Retained<NotchView>,
    /// The pill's glass and what is painted over it; hidden for the notch.
    backdrop: Retained<NSVisualEffectView>,
    tint: Retained<NotchView>,
    content: Option<Retained<NotchView>>,
    current: Option<Current>,
    /// Bumped whenever the popup's lifetime changes, so stale timers and
    /// animation completions can tell they no longer apply.
    generation: u64,
    visible: bool,
}

thread_local! {
    static CONTROLLER: RefCell<Option<Controller>> = const { RefCell::new(None) };
}

fn make_controller(mtm: MainThreadMarker) -> Controller {
    let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(200.0, 40.0));
    let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
    // SAFETY: NSWindow's designated initialiser, on the main thread.
    let panel: Retained<NotchWindow> = unsafe {
        msg_send![
            NotchWindow::alloc(mtm),
            initWithContentRect: frame,
            styleMask: style,
            backing: NSBackingStoreType::Buffered,
            defer: false,
        ]
    };
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::FullScreenAuxiliary
            | NSWindowCollectionBehavior::IgnoresCycle,
    );
    panel.setOpaque(false);
    panel.setBackgroundColor(Some(&NSColor::clearColor()));
    panel.setHasShadow(false);
    panel.setHidesOnDeactivate(false);
    panel.setFloatingPanel(true);
    // Above the menu bar (24) and status items (25). Set after
    // `setFloatingPanel`, which resets the level to the floating one (3).
    panel.setLevel(PANEL_LEVEL);
    panel.setBecomesKeyOnlyIfNeeded(true);
    panel.setMovable(false);
    panel.setExcludedFromWindowsMenu(true);
    // SAFETY: we keep our own strong reference; the window must not release
    // itself when closed.
    unsafe { panel.setReleasedWhenClosed(false) };

    let root = NotchView::new(
        mtm,
        frame,
        Role::Shape {
            notch: false,
            corner: 0.0,
        },
    );
    panel.setContentView(Some(&root));
    let backdrop = make_backdrop(mtm, frame);
    root.addSubview(&backdrop);
    let tint = NotchView::new(mtm, frame, Role::Tint { corner: 0.0 });
    tint.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );
    tint.setHidden(true);
    root.addSubview(&tint);
    Controller {
        panel,
        root,
        backdrop,
        tint,
        content: None,
        current: None,
        generation: 0,
        visible: false,
    }
}

fn with_controller<R>(mtm: MainThreadMarker, f: impl FnOnce(&mut Controller) -> R) -> R {
    CONTROLLER.with(|cell| {
        let mut slot = cell.borrow_mut();
        f(slot.get_or_insert_with(|| make_controller(mtm)))
    })
}

/// The window level the popup is shown at: above the menu bar (24) and
/// the status items (25), so it can cover the notch area.
pub const PANEL_LEVEL: isize = NSMainMenuWindowLevel + 3;

/// What the popup's window looks like to the window server right now. For
/// tests and diagnostics: these are the properties that decide whether the
/// popup can take keyboard focus away from the app the user is typing in.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PanelFacts {
    pub visible: bool,
    /// `NSWindow.level`.
    pub level: isize,
    /// The style mask contains `NSWindowStyleMaskNonactivatingPanel`.
    pub non_activating: bool,
    pub borderless: bool,
    pub can_become_key: bool,
    pub can_become_main: bool,
    /// The panel is the app's key window (must never be true).
    pub is_key: bool,
    pub is_main: bool,
    pub hides_on_deactivate: bool,
    /// Shown on every Space, including over full-screen apps.
    pub on_all_spaces: bool,
    pub frame: Rect,
}

/// The panel's current properties; `None` if no popup was ever shown in
/// this process (the panel is created lazily).
pub fn panel_facts(_mtm: MainThreadMarker) -> Option<PanelFacts> {
    CONTROLLER.with(|cell| {
        let slot = cell.borrow();
        let controller = slot.as_ref()?;
        let panel = &controller.panel;
        let style = panel.styleMask();
        let behavior = panel.collectionBehavior();
        Some(PanelFacts {
            visible: panel.isVisible(),
            level: panel.level(),
            non_activating: style.contains(NSWindowStyleMask::NonactivatingPanel),
            // Borderless is the zero mask: no title bar bit.
            borderless: !style.contains(NSWindowStyleMask::Titled),
            can_become_key: panel.canBecomeKeyWindow(),
            can_become_main: panel.canBecomeMainWindow(),
            is_key: panel.isKeyWindow(),
            is_main: panel.isMainWindow(),
            hides_on_deactivate: panel.hidesOnDeactivate(),
            on_all_spaces: behavior.contains(NSWindowCollectionBehavior::CanJoinAllSpaces)
                && behavior.contains(NSWindowCollectionBehavior::FullScreenAuxiliary),
            frame: rect_from(panel.frame()),
        })
    })
}

fn label(
    mtm: MainThreadMarker,
    text: &str,
    font: &NSFont,
    color: &NSColor,
    frame: NSRect,
) -> Retained<NSTextField> {
    let field = NSTextField::labelWithString(&NSString::from_str(text), mtm);
    field.setFont(Some(font));
    field.setTextColor(Some(color));
    field.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
    field.setFrame(frame);
    field
}

fn symbol(
    mtm: MainThreadMarker,
    name: &str,
    point_size: f64,
    tint: &NSColor,
) -> Option<Retained<NSImageView>> {
    let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(
        &NSString::from_str(name),
        None,
    )?;
    // SAFETY: reading an AppKit constant.
    let weight = unsafe { NSFontWeightSemibold };
    let config = NSImageSymbolConfiguration::configurationWithPointSize_weight(point_size, weight);
    let image = image.imageWithSymbolConfiguration(&config).unwrap_or(image);
    let view = NSImageView::imageViewWithImage(&image, mtm);
    view.setContentTintColor(Some(tint));
    view.setImageScaling(NSImageScaling::ScaleNone);
    Some(view)
}

fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
}

const GREEN: (f64, f64, f64) = (0.25, 0.86, 0.47);

/// Build the content view for a presentation. Returns the view, the code's
/// clickable rect and the status widgets (for "Copied" updates).
#[allow(clippy::type_complexity)]
fn build_content(
    mtm: MainThreadMarker,
    p: &Presentation,
) -> (
    Retained<NotchView>,
    Option<NSRect>,
    Option<(Retained<NSTextField>, Retained<NSImageView>)>,
) {
    let size = p.content_size();
    let (w, h) = (size.width, size.height);
    const TILE: f64 = 38.0;
    const LEFT: f64 = 16.0;
    const TEXT_X: f64 = LEFT + TILE + 12.0;
    let tile = rect(LEFT, ((h - TILE) / 2.0).round(), TILE, TILE);
    let view = NotchView::new(
        mtm,
        rect(0.0, 0.0, w, h),
        Role::Content {
            tile,
            accent: p.accent,
        },
    );
    // Layer-backed so its opacity can be animated.
    view.setWantsLayer(true);

    let glyph_name = match p.glyph {
        Glyph::Key => Glyph::Key.symbol(),
        Glyph::Envelope => Glyph::Envelope.symbol(),
    };
    if let Some(glyph) = symbol(mtm, glyph_name, 16.0, &white(0.96)) {
        glyph.setFrame(tile);
        view.addSubview(&glyph);
    }

    // SAFETY: reading AppKit constants.
    let (regular, medium, semibold) = unsafe {
        (
            NSFontWeightRegular,
            NSFontWeightMedium,
            NSFontWeightSemibold,
        )
    };
    let mut code_rect = None;
    let mut status_widgets = None;
    match &p.body {
        Body::Code {
            text,
            status,
            copied,
        } => {
            const STATUS_W: f64 = 96.0;
            const CHECK: f64 = 18.0;
            let header = if p.caption.is_empty() {
                p.title.clone()
            } else {
                format!("{}  ·  {}", p.title, p.caption)
            };
            let title = label(
                mtm,
                &header,
                &NSFont::systemFontOfSize_weight(12.0, medium),
                &white(0.58),
                rect(TEXT_X, h - 12.0 - 16.0, w - TEXT_X - 16.0, 16.0),
            );
            view.addSubview(&title);

            let code_frame = rect(
                TEXT_X - 1.0,
                9.0,
                w - TEXT_X - STATUS_W - CHECK - 22.0,
                32.0,
            );
            let code = label(
                mtm,
                text,
                &NSFont::monospacedSystemFontOfSize_weight(26.0, semibold),
                &white(1.0),
                code_frame,
            );
            view.addSubview(&code);
            code_rect = Some(code_frame);

            let colour = if *copied {
                rgba(GREEN.0, GREEN.1, GREEN.2, 1.0)
            } else {
                white(0.5)
            };
            let status_label = label(
                mtm,
                status,
                &NSFont::systemFontOfSize_weight(12.0, medium),
                &colour,
                rect(w - 16.0 - CHECK - 5.0 - STATUS_W, 17.0, STATUS_W, 16.0),
            );
            status_label.setAlignment(NSTextAlignment::Right);
            view.addSubview(&status_label);
            if let Some(check) = symbol(
                mtm,
                "checkmark.circle.fill",
                13.0,
                &rgba(GREEN.0, GREEN.1, GREEN.2, 1.0),
            ) {
                check.setFrame(rect(w - 16.0 - CHECK, 16.0, CHECK, CHECK));
                check.setHidden(!*copied);
                view.addSubview(&check);
                status_widgets = Some((status_label, check));
            }
        }
        Body::Mail { subject, snippet } => {
            const CAPTION_W: f64 = 96.0;
            let title = label(
                mtm,
                &p.title,
                &NSFont::systemFontOfSize_weight(13.0, semibold),
                &white(0.96),
                rect(TEXT_X, h - 11.0 - 17.0, w - TEXT_X - CAPTION_W - 24.0, 17.0),
            );
            view.addSubview(&title);
            let caption = label(
                mtm,
                &p.caption,
                &NSFont::systemFontOfSize_weight(11.0, medium),
                &white(0.45),
                rect(w - 16.0 - CAPTION_W, h - 12.0 - 15.0, CAPTION_W, 14.0),
            );
            caption.setAlignment(NSTextAlignment::Right);
            view.addSubview(&caption);
            let subject = label(
                mtm,
                subject,
                &NSFont::systemFontOfSize_weight(12.0, regular),
                &white(0.82),
                rect(TEXT_X, h - 11.0 - 17.0 - 18.0, w - TEXT_X - 16.0, 16.0),
            );
            view.addSubview(&subject);
            let snippet = label(
                mtm,
                snippet,
                &NSFont::systemFontOfSize_weight(11.0, regular),
                &white(0.48),
                rect(
                    TEXT_X,
                    h - 11.0 - 17.0 - 18.0 - 17.0,
                    w - TEXT_X - 16.0,
                    15.0,
                ),
            );
            view.addSubview(&snippet);
        }
    }
    (view, code_rect, status_widgets)
}

fn timing(c1x: f32, c1y: f32, c2x: f32, c2y: f32) -> Retained<CAMediaTimingFunction> {
    CAMediaTimingFunction::functionWithControlPoints(c1x, c1y, c2x, c2y)
}

/// Run an AppKit animation group on the panel frame, the panel opacity and
/// the content opacity.
#[allow(clippy::too_many_arguments)]
fn animate(
    panel: &NotchWindow,
    content: Option<&NotchView>,
    frame: NSRect,
    panel_alpha: f64,
    content_alpha: f64,
    duration_ms: u64,
    curve: &CAMediaTimingFunction,
    done: impl Fn() + 'static,
) {
    let panel = panel.retain();
    let content = content.map(|c| c.retain());
    let curve = curve.retain();
    let changes = RcBlock::new(move |context: NonNull<NSAnimationContext>| {
        // SAFETY: AppKit passes the current, valid animation context.
        let context = unsafe { context.as_ref() };
        context.setDuration(duration_ms as f64 / 1000.0);
        context.setTimingFunction(Some(&curve));
        context.setAllowsImplicitAnimation(true);
        // SAFETY: `animator` returns a proxy that accepts the receiver's
        // animatable setters.
        let proxy: Retained<NotchWindow> = unsafe { msg_send![&*panel, animator] };
        proxy.setFrame_display(frame, true);
        proxy.setAlphaValue(panel_alpha);
        if let Some(content) = &content {
            let proxy: Retained<NotchView> = unsafe { msg_send![&**content, animator] };
            proxy.setAlphaValue(content_alpha);
        }
    });
    let completion = RcBlock::new(done);
    NSAnimationContext::runAnimationGroup_completionHandler(&changes, Some(&completion));
}

fn show(
    mtm: MainThreadMarker,
    request: NotchRequest,
    events: Arc<EventBus<PlatformEvent>>,
    clipboard: Option<Arc<dyn Clipboard>>,
    placement: Placement,
) {
    let mut screens = screen_metrics(mtm);
    if placement == Placement::ForcePill {
        for screen in &mut screens {
            screen.safe_area_top = 0.0;
        }
    }
    let Some(index) = layout::pick_screen(&screens) else {
        return; // Headless: nothing to show the popup on.
    };
    let pres = presentation(&request);
    let layout = layout::layout(&screens[index], pres.content_size());
    let duration = Duration::from_millis(clamp_duration_ms(request.duration_ms));

    let generation = with_controller(mtm, |c| {
        c.generation += 1;
        let generation = c.generation;

        if let Some(old) = c.content.take() {
            old.removeFromSuperview();
        }
        let (content, code_rect, status) = build_content(mtm, &pres);
        let size = pres.content_size();
        c.root.ivars().role.set(Role::Shape {
            notch: layout.is_notch(),
            corner: layout.corner_radius,
        });
        c.panel.setHasShadow(!layout.is_notch());
        // The pill is glass; the notch shape is drawn black by the root.
        let pill = !layout.is_notch();
        c.backdrop.setHidden(!pill);
        c.tint.setHidden(!pill);
        if pill {
            c.backdrop
                .setMaskImage(Some(&pill_mask(layout.corner_radius)));
            c.tint.ivars().role.set(Role::Tint {
                corner: layout.corner_radius,
            });
            c.tint.setNeedsDisplay(true);
        }

        let expanded = ns_rect(layout.expanded);
        let was_visible = c.visible;
        if was_visible {
            // Replace in place: no second entrance animation.
            c.panel.setFrame_display(expanded, true);
            c.panel.setAlphaValue(1.0);
        } else {
            c.panel.setFrame_display(ns_rect(layout.collapsed), true);
            c.panel
                .setAlphaValue(if layout.is_notch() { 1.0 } else { 0.0 });
            content.setAlphaValue(0.0);
        }
        // Bottom-centred in whatever size the shape currently has.
        let bounds = c.root.bounds();
        c.backdrop.setFrame(bounds);
        c.tint.setFrame(bounds);
        content.setFrame(rect(
            ((bounds.size.width - size.width) / 2.0).round(),
            0.0,
            size.width,
            size.height,
        ));
        content.setAutoresizingMask(NSAutoresizingMaskOptions::ViewNotSizable);
        c.root.addSubview(&content);
        c.root.setNeedsDisplay(true);

        c.current = Some(Current {
            request,
            layout,
            code_rect,
            content_size: NSSize::new(size.width, size.height),
            status,
            events,
            clipboard,
        });
        c.visible = true;
        // Never `makeKeyAndOrderFront`: the popup must not take focus.
        c.panel.orderFrontRegardless();

        if !was_visible {
            let panel = c.panel.clone();
            animate(
                &c.panel,
                Some(&content),
                expanded,
                1.0,
                1.0,
                OPEN_MS,
                // A little overshoot, like the Dynamic Island.
                &timing(0.22, 1.16, 0.36, 1.0),
                move || panel.invalidateShadow(),
            );
        }
        c.content = Some(content);
        generation
    });
    schedule_dismiss(generation, duration);
}

fn schedule_dismiss(generation: u64, after: Duration) {
    on_main_after(after, move |_| {
        dismiss(Some((generation, NotchInteraction::Dismissed)));
    });
}

/// Slide the popup back. With `Some((generation, interaction))` it only acts
/// if that generation is still current and reports the interaction; with
/// `None` (programmatic dismiss) it always acts and reports nothing.
fn dismiss(reason: Option<(u64, NotchInteraction)>) {
    let report = CONTROLLER.with(|cell| {
        let mut slot = cell.borrow_mut();
        let c = slot.as_mut()?;
        if !c.visible {
            return None;
        }
        if let Some((generation, _)) = reason
            && generation != c.generation
        {
            return None;
        }
        c.generation += 1;
        c.visible = false;
        let generation = c.generation;
        let current = c.current.take()?;
        let collapsed = ns_rect(current.layout.collapsed);
        let panel = c.panel.clone();
        animate(
            &c.panel,
            c.content.as_deref(),
            collapsed,
            if current.layout.is_notch() { 1.0 } else { 0.0 },
            0.0,
            CLOSE_MS,
            &timing(0.4, 0.0, 0.9, 0.6),
            move || {
                // A new popup may have appeared while this one was closing.
                let still_closed = CONTROLLER.with(|cell| {
                    cell.borrow()
                        .as_ref()
                        .is_some_and(|c| c.generation == generation && !c.visible)
                });
                if still_closed {
                    panel.orderOut(None);
                }
            },
        );
        reason.map(|(_, interaction)| {
            (
                current.events,
                PlatformEvent::NotchInteracted {
                    interaction,
                    thread: current.request.thread,
                    message_id: current.request.message_id,
                },
            )
        })
    });
    // Published outside the borrow: subscribers may call back into us.
    if let Some((events, event)) = report {
        events.publish(event);
    }
}

/// A click at `point` (root view coordinates).
fn handle_click(point: NSPoint, bounds: NSRect) {
    // Built once per click and consumed at once; boxing would buy nothing.
    #[allow(clippy::large_enum_variant)]
    enum Outcome {
        CopyAgain {
            generation: u64,
            duration: Duration,
            events: Arc<EventBus<PlatformEvent>>,
            event: PlatformEvent,
        },
        Open(u64),
    }
    let outcome = CONTROLLER.with(|cell| {
        let mut slot = cell.borrow_mut();
        let c = slot.as_mut()?;
        if !c.visible {
            return None;
        }
        let current = c.current.as_ref()?;
        // Content is bottom-centred in the root view.
        let origin_x = (bounds.size.width - current.content_size.width) / 2.0;
        let on_code = current.code_rect.is_some_and(|r| {
            let (x, y) = (point.x - origin_x, point.y);
            // A little slack around the digits.
            x >= r.origin.x - 8.0
                && x <= r.origin.x + r.size.width + 8.0
                && y >= r.origin.y - 6.0
                && y <= r.origin.y + r.size.height + 6.0
        });
        let code = match &current.request.content {
            NotchContent::OneTimeCode { code, .. } if on_code => Some(code),
            _ => None,
        };
        match code {
            Some(code) => {
                let copied = match &current.clipboard {
                    Some(clipboard) => clipboard.copy_concealed(&code.code).is_ok(),
                    // No clipboard attached: the app copies on the event.
                    None => true,
                };
                if copied && let Some((label, check)) = &current.status {
                    label.setStringValue(&NSString::from_str(STATUS_COPIED));
                    label.setTextColor(Some(&rgba(GREEN.0, GREEN.1, GREEN.2, 1.0)));
                    check.setHidden(false);
                }
                let event = PlatformEvent::NotchInteracted {
                    interaction: NotchInteraction::CopyAgain,
                    thread: current.request.thread.clone(),
                    message_id: current.request.message_id.clone(),
                };
                let duration =
                    Duration::from_millis(clamp_duration_ms(current.request.duration_ms));
                let events = current.events.clone();
                // Restart the timer: the user is evidently using it.
                c.generation += 1;
                Some(Outcome::CopyAgain {
                    generation: c.generation,
                    duration,
                    events,
                    event,
                })
            }
            None => Some(Outcome::Open(c.generation)),
        }
    });
    match outcome {
        Some(Outcome::CopyAgain {
            generation,
            duration,
            events,
            event,
        }) => {
            events.publish(event);
            schedule_dismiss(generation, duration);
        }
        Some(Outcome::Open(generation)) => dismiss(Some((generation, NotchInteraction::Open))),
        None => {}
    }
}
