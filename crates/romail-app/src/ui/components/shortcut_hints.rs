//! Hold ⌘ (Ctrl on Windows) for two seconds and every button on screen shows
//! its shortcut in a small key badge.
//!
//! ```text
//! // A window's root view, once:
//! div().map(shortcut_hints::listen)
//! cx.observe_window_activation(window, |_, window, cx| {
//!     shortcut_hints::window_activation_changed(window, cx)
//! })
//! // A hand-built control (Button and IconButton do this themselves):
//! el.children(shortcut_hints::badge(id, keys, Placement::Below, window, cx))
//! ```
//!
//! * ⌘ going down alone starts a single two-second timer (no frame loop:
//!   idle CPU stays at zero). Any other key, any other modifier, releasing
//!   ⌘, a mouse press or the window losing focus cancels it, or hides the
//!   badges if they are up.
//! * The hints never take input: nothing here stops propagation, so ⌘K
//!   pressed while holding works exactly as before (and hides the badges).
//! * Badges paint above everything in their layer, outside any clipping, and
//!   take no part in layout: showing them moves nothing.
//! * They fade and grow in over 120 ms and fade out on release, driven by
//!   frames only while that lasts; under Reduce Motion they appear and go
//!   at once.

use super::KeyHint;
use super::motion::{self, Easing};
use gpui::{
    AnyElement, AnyWindowHandle, App, Bounds, Element, ElementId, Global, GlobalElementId,
    InspectorElementId, InteractiveElement, IntoElement, LayoutId, Modifiers,
    ModifiersChangedEvent, ParentElement, Pixels, RenderOnce, SharedString, Styled, Subscription,
    Task, Window, div, prelude::FluentBuilder, px,
};
use std::cell::Cell;
use std::time::{Duration, Instant};

/// How long ⌘ has to be held alone before the badges show.
pub const HOLD: Duration = Duration::from_secs(2);
/// The fade (and grow) in.
const FADE_IN: Duration = Duration::from_millis(120);
/// The fade out: a little quicker, the user has already moved on.
const FADE_OUT: Duration = Duration::from_millis(90);
/// How far a badge reaches over the edge of its control.
const OVERLAP: Pixels = px(5.);
/// Paint priority of the badges: that of the modal layer, so a badge in the
/// panes is drawn under an open dialog while one inside the dialog (drawn
/// after it) is on top; toasts and menus (2) stay above.
const PRIORITY: usize = 1;

/// Where a badge sits on its control.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    /// Centred under the control, over its lower edge (icon buttons).
    Below,
    /// Under the control's trailing end, over its lower edge (text buttons).
    BelowTrailing,
    /// Centred over the control, across its upper edge: every other button
    /// of a row too tight for its badges side by side (the composer's
    /// formatting bar).
    Above,
}

/// The app-wide state: one window shows hints at a time (the one ⌘ is held
/// in).
#[derive(Default)]
pub struct ShortcutHints {
    /// The window the badges are showing in, or fading out of.
    window: Option<AnyWindowHandle>,
    shown: bool,
    /// When `shown` last changed.
    since: Option<Instant>,
    /// The hold being timed, and the window it is in.
    hold: Option<(AnyWindowHandle, Task<()>)>,
    /// A frame is already asked for (one per frame, however many badges).
    frame_pending: bool,
    /// The window whose panes a dialog covers this frame: only the
    /// dialog's own controls show badges there.
    covered: Cell<Option<AnyWindowHandle>>,
    /// How many dialogs ([`scope`]) the element being laid out is inside.
    scope_depth: Cell<usize>,
    /// Sees every key press in every window, before anything handles it.
    _keys: Option<Subscription>,
}

impl Global for ShortcutHints {}

impl ShortcutHints {
    /// 0 (no badges) to 1 (fully shown), and whether that is still moving.
    fn progress(&self, now: Instant, reduce_motion: bool) -> (f32, bool) {
        let target = if self.shown { 1.0 } else { 0.0 };
        let Some(since) = self.since.filter(|_| !reduce_motion) else {
            return (target, false);
        };
        let length = motion::scaled(if self.shown { FADE_IN } else { FADE_OUT });
        let t = (now.saturating_duration_since(since).as_secs_f32() / length.as_secs_f32()).min(1.);
        let eased = Easing::EaseOut.apply(t);
        (motion::lerp(1.0 - target, target, eased), t < 1.)
    }
}

/// Whether the badges are up in `window` (fully or fading in).
pub fn visible(window: &Window, cx: &App) -> bool {
    cx.try_global::<ShortcutHints>()
        .is_some_and(|hints| hints.shown && hints.window == Some(window.window_handle()))
}

/// Whether a dialog covers the rest of `window` this frame (the shell
/// calls this as it renders, before its panes are laid out): the badges of
/// controls under it stay hidden, those inside [`scope`] show.
pub fn set_covered(window: &Window, covered: bool, cx: &App) {
    if let Some(hints) = cx.try_global::<ShortcutHints>() {
        let handle = window.window_handle();
        if covered {
            hints.covered.set(Some(handle));
        } else if hints.covered.get() == Some(handle) {
            hints.covered.set(None);
        }
    }
}

/// Marks `content` as a dialog's: its controls show badges while the
/// window is [covered](set_covered).
pub fn scope(content: impl IntoElement) -> impl IntoElement {
    HintScope {
        child: content.into_any_element(),
    }
}

/// Whether a ⌘ hold is being timed.
pub fn holding(cx: &App) -> bool {
    cx.try_global::<ShortcutHints>()
        .is_some_and(|hints| hints.hold.is_some())
}

/// The keyboard and mouse listeners a window's root element needs.
pub fn listen<E: InteractiveElement>(el: E) -> E {
    el.on_modifiers_changed(|event: &ModifiersChangedEvent, window, cx| {
        modifiers_changed(event.modifiers, window, cx);
    })
    .capture_any_mouse_down(|_, _, cx| dismiss(cx))
}

/// Call from the root view's `observe_window_activation`.
pub fn window_activation_changed(window: &Window, cx: &mut App) {
    if !window.is_window_active() {
        dismiss(cx);
    }
}

/// ⌘ alone (Ctrl alone on Windows): nothing else held.
fn primary_alone(modifiers: Modifiers) -> bool {
    let alone = if cfg!(windows) {
        Modifiers {
            control: true,
            ..Default::default()
        }
    } else {
        Modifiers::command()
    };
    modifiers == alone
}

/// The modifiers in `window` changed: ⌘ alone starts the hold, anything
/// else ends it.
pub fn modifiers_changed(modifiers: Modifiers, window: &Window, cx: &mut App) {
    if !primary_alone(modifiers) {
        dismiss(cx);
        return;
    }
    let handle = window.window_handle();
    ensure_installed(cx);
    let hints = cx.global::<ShortcutHints>();
    if hints.hold.is_some() || (hints.shown && hints.window == Some(handle)) {
        return;
    }
    let timer = cx.spawn(async move |cx| {
        cx.background_executor().timer(HOLD).await;
        cx.update(|cx| show(handle, cx));
    });
    cx.global_mut::<ShortcutHints>().hold = Some((handle, timer));
}

fn ensure_installed(cx: &mut App) {
    if cx.try_global::<ShortcutHints>().is_some() {
        return;
    }
    // Interceptors run before key bindings and text input, and never stop
    // them: the key still does what it always does.
    let keys = cx.intercept_keystrokes(|_, _, cx| dismiss(cx));
    cx.set_global(ShortcutHints {
        _keys: Some(keys),
        ..Default::default()
    });
}

/// The hold lasted: show the badges in `handle`.
fn show(handle: AnyWindowHandle, cx: &mut App) {
    let now = motion::now(cx);
    let hints = cx.global_mut::<ShortcutHints>();
    if hints.hold.as_ref().map(|(window, _)| *window) != Some(handle) {
        return;
    }
    // Dropping the task inside its own run is fine: it has finished.
    hints.hold = None;
    if let Some(previous) = hints.window.filter(|window| *window != handle) {
        refresh(previous, cx);
    }
    let hints = cx.global_mut::<ShortcutHints>();
    hints.window = Some(handle);
    hints.shown = true;
    hints.since = Some(now);
    refresh(handle, cx);
}

/// Cancel the hold, hide the badges.
pub fn dismiss(cx: &mut App) {
    let now = motion::now(cx);
    if !cx.has_global::<ShortcutHints>() {
        return;
    }
    let hints = cx.global_mut::<ShortcutHints>();
    hints.hold = None;
    if !hints.shown {
        return;
    }
    hints.shown = false;
    hints.since = Some(now);
    if let Some(window) = hints.window {
        // Deferred: this runs inside the window's own key or mouse dispatch.
        cx.defer(move |cx| refresh(window, cx));
    }
}

/// Redraw all of `window`, its cached views included (the sidebar).
fn refresh(window: AnyWindowHandle, cx: &mut App) {
    window.update(cx, |_, window, _| window.refresh()).ok();
}

/// The badge for a control showing `keys` (display form: `⌘K`, `e`, `g i`),
/// while the hints are up in `window`; `None` otherwise. Add it as a child
/// of the control: it lays out over the control's own box (position
/// absolute) and paints, unclipped, above the layer it is in. `id` names it
/// for tests: `"{id}-shortcut {keys}"`.
pub fn badge(
    id: &ElementId,
    keys: &str,
    placement: Placement,
    window: &mut Window,
    cx: &mut App,
) -> Option<AnyElement> {
    if keys.is_empty() {
        return None;
    }
    let hints = cx.try_global::<ShortcutHints>()?;
    let handle = window.window_handle();
    if hints.window != Some(handle)
        || (hints.covered.get() == Some(handle) && hints.scope_depth.get() == 0)
    {
        return None;
    }
    let reduce_motion = motion::prefs(cx).reduce_motion;
    let (progress, moving) = hints.progress(motion::now(cx), reduce_motion);
    if moving && !hints.frame_pending {
        cx.global_mut::<ShortcutHints>().frame_pending = true;
        window.on_next_frame(|window, cx| {
            if cx.has_global::<ShortcutHints>() {
                cx.global_mut::<ShortcutHints>().frame_pending = false;
            }
            window.refresh();
        });
    }
    let hints = cx.global::<ShortcutHints>();
    if !hints.shown && progress <= 0. {
        return None;
    }
    // Grows to full size as it fades in (GPUI has no scale transform for
    // boxes; the chip's box grows around text of a fixed size).
    let height = px(17.) * motion::lerp(0.8, 1.0, progress);
    let selector = {
        let id = id.clone();
        let keys = keys.to_owned();
        move || format!("{id}-shortcut {keys}")
    };
    let chip = div()
        .flex()
        .flex_none()
        .opacity(progress)
        .debug_selector(selector)
        .child(KeyHint::new(SharedString::from(keys.to_owned())).badge(height));
    // A box over the control's own; the chip hangs off its lower edge.
    let row = div()
        .absolute()
        .left_0()
        .right_0()
        .h(height)
        .flex()
        .items_center()
        .map(|row| match placement {
            Placement::Below => row.bottom(OVERLAP - height).justify_center(),
            Placement::BelowTrailing => row.bottom(OVERLAP - height).justify_end(),
            Placement::Above => row.top(OVERLAP - height).justify_center(),
        })
        .child(chip);
    Some(
        BadgeLayer {
            child: Some(row.into_any_element()),
            above: placement == Placement::Above,
        }
        .into_any_element(),
    )
}

/// See [`scope`]. Controls render (`RenderOnce`, views) while their parent
/// is laid out, so counting during layout tells them they are inside.
struct HintScope {
    child: AnyElement,
}

fn adjust_depth(cx: &App, by: isize) {
    if let Some(hints) = cx.try_global::<ShortcutHints>() {
        let depth = hints.scope_depth.get().saturating_add_signed(by);
        hints.scope_depth.set(depth);
    }
}

impl Element for HintScope {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        adjust_depth(cx, 1);
        let layout = self.child.request_layout(window, cx);
        adjust_depth(cx, -1);
        (layout, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        _prepaint: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.paint(window, cx);
    }
}

/// [`badge`] as a child element, for hand-built controls that have no
/// `Window` at hand: `el.child(ShortcutBadge::new(id, keys, Placement::Below))`.
/// While the hints are down it is an empty, absolutely positioned box (it
/// takes no room).
#[derive(IntoElement)]
pub struct ShortcutBadge {
    id: ElementId,
    keys: SharedString,
    placement: Placement,
}

impl ShortcutBadge {
    pub fn new(
        id: impl Into<ElementId>,
        keys: impl Into<SharedString>,
        placement: Placement,
    ) -> Self {
        Self {
            id: id.into(),
            keys: keys.into(),
            placement,
        }
    }
}

impl RenderOnce for ShortcutBadge {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        badge(&self.id, &self.keys, self.placement, window, cx)
            .unwrap_or_else(|| div().absolute().into_any_element())
    }
}

/// Lays its child out in place and paints it later, above the layer and
/// outside any clipping, like [`gpui::deferred`]; unlike it, only when the
/// control is on screen (its middle inside the area its ancestors clip to),
/// so a button scrolled out of a list leaves no badge floating over the
/// toolbar.
struct BadgeLayer {
    child: Option<AnyElement>,
    /// The chip's row is over the control's upper edge, not its lower one.
    above: bool,
}

impl Element for BadgeLayer {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let child = self.child.as_mut().expect("laid out once");
        (child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        window: &mut Window,
        _cx: &mut App,
    ) {
        // `bounds` is the chip's row, over one edge of the control: a
        // point just inside that edge stands for the control.
        let y = if self.above {
            bounds.bottom() + px(1.)
        } else {
            bounds.top() - px(1.)
        };
        let anchor = gpui::point(bounds.center().x, y);
        if !window.content_mask().bounds.contains(&anchor) {
            return;
        }
        if let Some(child) = self.child.take() {
            let offset = window.element_offset();
            window.defer_draw(child, offset, PRIORITY, None);
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        _prepaint: &mut (),
        _window: &mut Window,
        _cx: &mut App,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_primary_modifier_alone_starts_a_hold() {
        let primary = if cfg!(windows) {
            Modifiers {
                control: true,
                ..Default::default()
            }
        } else {
            Modifiers::command()
        };
        assert!(primary_alone(primary));
        assert!(!primary_alone(Modifiers::default()));
        assert!(!primary_alone(Modifiers {
            shift: true,
            ..primary
        }));
        assert!(!primary_alone(Modifiers {
            alt: true,
            ..primary
        }));
    }

    #[test]
    fn badges_fade_in_and_out_and_snap_under_reduce_motion() {
        let start = Instant::now();
        let mut hints = ShortcutHints {
            shown: true,
            since: Some(start),
            ..Default::default()
        };
        assert_eq!(hints.progress(start, false), (0.0, true));
        let (mid, moving) = hints.progress(start + FADE_IN / 2, false);
        assert!(mid > 0.5 && mid < 1.0 && moving, "{mid}");
        assert_eq!(hints.progress(start + FADE_IN, false), (1.0, false));
        assert_eq!(hints.progress(start, true), (1.0, false));

        hints.shown = false;
        assert_eq!(hints.progress(start, false), (1.0, true));
        assert_eq!(hints.progress(start + FADE_OUT, false), (0.0, false));
        assert_eq!(hints.progress(start, true), (0.0, false));
    }
}
