//! Hold ⌘ (Ctrl on Windows) for a moment and every control with a ⌘
//! shortcut, and every icon-only control with any shortcut, shows it in a
//! small key cap beside it.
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
//! * ⌘ going down alone starts a single 600 ms timer (no frame loop:
//!   idle CPU stays at zero), so ⌘C and friends never flash them. Any other
//!   key, any other modifier, releasing ⌘, a mouse press or the window
//!   losing focus cancels it, or hides the badges if they are up.
//! * On a control with a text label only chords with ⌘ get a badge
//!   (holding ⌘ answers "what does ⌘ do here"); an icon-only control shows
//!   its letter too (`E`, `⇧U`), since nothing else on screen tells it.
//! * The hints never take input: nothing here stops propagation, so ⌘K
//!   pressed while holding works exactly as before (and hides the badges).
//! * Badges paint above everything in their layer, outside any clipping, and
//!   take no part in layout: showing them moves nothing. Each sits at the
//!   same spot of its control ([`Placement`]), inside the window and clear
//!   of the badges placed before it; a control that is scrolled away,
//!   folded or under a dialog has none.
//! * They fade in and out over 100 ms, driven by frames only while that
//!   lasts; under Reduce Motion they appear and go at once.

use super::motion::{self, Easing};
use crate::theme::{Theme, radius, text};
use gpui::{
    AnyElement, AnyWindowHandle, App, AvailableSpace, Bounds, Element, ElementId, FontWeight,
    Global, GlobalElementId, InspectorElementId, InteractiveElement, IntoElement, LayoutId,
    Modifiers, ModifiersChangedEvent, ParentElement, Pixels, Point, RenderOnce, SharedString, Size,
    Styled, Subscription, Task, Window, div, point, px,
};
use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

/// How long ⌘ has to be held alone before the badges show.
pub const HOLD: Duration = Duration::from_millis(600);
/// The fade in.
const FADE_IN: Duration = Duration::from_millis(100);
/// The fade out.
const FADE_OUT: Duration = Duration::from_millis(100);
/// Height of a key cap.
const CHIP_HEIGHT: Pixels = px(18.);
/// How far a badge under (or over) its control reaches over that edge.
const OVERLAP: Pixels = px(4.);
/// How far a badge on a row's trailing end stays from it.
const INSET: Pixels = px(0.);
/// The least room between two badges.
const GAP: Pixels = px(3.);
/// The least room between a badge and the window's edge.
const EDGE: Pixels = px(4.);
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
    /// Inside the control's trailing end, centred on its height (list rows).
    Trailing,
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
    /// Where each badge is (window, name, bounds), so the next one keeps
    /// clear of it. Emptied whenever the badges show or go.
    placed: RefCell<Vec<(AnyWindowHandle, SharedString, Bounds<Pixels>)>>,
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
    hints.placed.get_mut().clear();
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
    hints.placed.get_mut().clear();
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
/// while the hints are up in `window`; `None` otherwise, and always `None`
/// for a key without ⌘ (Ctrl on Windows) on a control whose label says what
/// it does: there holding ⌘ shows what ⌘ does. (An icon-only control shows
/// its letter too: [`icon_badge`].) Add it as a child of the control: it
/// covers the control's own box (position absolute) and paints its chip,
/// unclipped, above the layer it is in, kept inside the window and clear of
/// the other badges. `id` names it for tests: `"{id}-shortcut {keys}"`.
pub fn badge(
    id: &ElementId,
    keys: &str,
    placement: Placement,
    window: &mut Window,
    cx: &mut App,
) -> Option<AnyElement> {
    if !uses_primary(keys) {
        return None;
    }
    any_badge(id, keys, placement, window, cx)
}

/// [`badge`] for a control with no text of its own (an icon, a glyph):
/// every key shows, letters included (`E`, `⇧U`), since holding ⌘ is the
/// only way to see them.
pub fn icon_badge(
    id: &ElementId,
    keys: &str,
    placement: Placement,
    window: &mut Window,
    cx: &mut App,
) -> Option<AnyElement> {
    if keys.trim().is_empty() {
        return None;
    }
    any_badge(id, keys, placement, window, cx)
}

fn any_badge(
    id: &ElementId,
    keys: &str,
    placement: Placement,
    window: &mut Window,
    cx: &mut App,
) -> Option<AnyElement> {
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
    let selector: SharedString = format!("{id}-shortcut {keys}").into();
    let chip = chip(keys, progress, selector.clone(), cx);
    Some(
        BadgeLayer {
            child: Some(
                Placed {
                    frame: div().absolute().inset_0().into_any_element(),
                    chip: Some(chip),
                    placement,
                    key: selector,
                    window: handle,
                }
                .into_any_element(),
            ),
        }
        .into_any_element(),
    )
}

/// Whether `keys` (display form) is a chord with ⌘ (Ctrl on Windows).
fn uses_primary(keys: &str) -> bool {
    let primary = if cfg!(windows) { "Ctrl+" } else { "⌘" };
    !keys.is_empty() && keys.split(' ').any(|chord| chord.contains(primary))
}

/// The text of a badge: macOS writes the letter of a chord in capitals
/// (`⌘K`, `⌃⌘S`), as the help overlay does.
fn label(keys: &str) -> String {
    keys.split(' ')
        .filter(|chord| !chord.is_empty())
        .map(crate::ui::help::shortcut_keys::capitalise_chord)
        .collect::<Vec<_>>()
        .join(" ")
}

/// One key cap with the whole chord in it, like the keys in a macOS menu:
/// the popover surface, a hairline border and a soft shadow so it reads over
/// light, dark and glass alike, in the interface font (its ⌘⇧⌥⌃ glyphs).
fn chip(keys: &str, opacity: f32, selector: SharedString, cx: &App) -> AnyElement {
    let theme = Theme::get(cx);
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .h(CHIP_HEIGHT)
        .min_w(CHIP_HEIGHT)
        .px(px(5.))
        .rounded(radius::SM)
        .bg(theme.panel_solid)
        .border_1()
        .border_color(theme.border_strong)
        .shadow(theme.shadow_badge())
        .font_family(theme.font_ui.clone())
        .text_size(text::XS)
        .line_height(px(13.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.text)
        .whitespace_nowrap()
        .opacity(opacity)
        .debug_selector(move || selector.to_string())
        .child(SharedString::from(label(keys)))
        .into_any_element()
}

/// Where the chip of a control with `control` bounds and a chip of `size`
/// goes, before it is kept inside the window and clear of the others.
fn ideal(control: Bounds<Pixels>, size: Size<Pixels>, placement: Placement) -> Bounds<Pixels> {
    let centre_x = control.center().x - size.width / 2.;
    let below = control.bottom() - OVERLAP;
    let origin = match placement {
        Placement::Below => point(centre_x, below),
        Placement::BelowTrailing => point(control.right() - size.width, below),
        Placement::Above => point(centre_x, control.top() - size.height + OVERLAP),
        Placement::Trailing => point(
            control.right() - size.width - INSET,
            control.center().y - size.height / 2.,
        ),
    };
    Bounds { origin, size }
}

/// [`ideal`], on the other side of the control when that side would run
/// past the window's edge (the settings button at the foot of the window).
fn fitting(
    control: Bounds<Pixels>,
    size: Size<Pixels>,
    placement: Placement,
    area: Size<Pixels>,
) -> Bounds<Pixels> {
    let wanted = ideal(control, size, placement);
    let flipped = match placement {
        Placement::Below | Placement::BelowTrailing if wanted.bottom() > area.height - EDGE => {
            // Beside the control where there is room (the settings button
            // at the foot of the sidebar), so it covers nothing above.
            let beside = Bounds {
                origin: point(control.right() + GAP, control.center().y - size.height / 2.),
                size,
            };
            if beside.right() <= area.width - EDGE {
                return beside;
            }
            Placement::Above
        }
        Placement::Above if wanted.top() < EDGE => Placement::Below,
        _ => return wanted,
    };
    let mut other = ideal(control, size, flipped);
    if placement == Placement::BelowTrailing {
        other.origin.x = wanted.origin.x;
    }
    other
}

/// `wanted` moved the least it takes to be inside `area` (inset by
/// [`EDGE`]) and clear of every bounds in `taken` (by [`GAP`]).
fn place(wanted: Bounds<Pixels>, taken: &[Bounds<Pixels>], area: Size<Pixels>) -> Bounds<Pixels> {
    let size = wanted.size;
    let clamp = |origin: Point<Pixels>| {
        let max_x = (area.width - size.width - EDGE).max(EDGE);
        let max_y = (area.height - size.height - EDGE).max(EDGE);
        Bounds {
            origin: point(origin.x.clamp(EDGE, max_x), origin.y.clamp(EDGE, max_y)),
            size,
        }
    };
    let free = |bounds: &Bounds<Pixels>| {
        let grown = bounds.dilate(GAP / 2.);
        !taken.iter().any(|t| t.dilate(GAP / 2.).intersects(&grown))
    };
    let first = clamp(wanted.origin);
    if free(&first) {
        return first;
    }
    // Beside, under or over a badge in the way, nearest first; sideways
    // is preferred (a row of badges stays a row).
    let distance = |bounds: &Bounds<Pixels>| {
        let d = bounds.origin - wanted.origin;
        f32::from(d.x).abs() + 1.5 * f32::from(d.y).abs()
    };
    let mut best: Option<Bounds<Pixels>> = None;
    for t in taken {
        for origin in [
            point(t.right() + GAP, wanted.origin.y),
            point(t.left() - GAP - size.width, wanted.origin.y),
            point(wanted.origin.x, t.bottom() + GAP),
            point(wanted.origin.x, t.top() - GAP - size.height),
        ] {
            let candidate = clamp(origin);
            if free(&candidate) && best.is_none_or(|b| distance(&candidate) < distance(&b)) {
                best = Some(candidate);
            }
        }
    }
    best.unwrap_or(first)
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
    icon_only: bool,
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
            icon_only: false,
        }
    }

    /// The control has no text of its own: letters show too
    /// ([`icon_badge`]).
    pub fn icon_only(mut self) -> Self {
        self.icon_only = true;
        self
    }
}

impl RenderOnce for ShortcutBadge {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let badge = if self.icon_only { icon_badge } else { badge };
        badge(&self.id, &self.keys, self.placement, window, cx)
            .unwrap_or_else(|| div().absolute().into_any_element())
    }
}

/// Lays its child (a [`Placed`]) out in place and paints it later, above
/// the layer and outside any clipping, like [`gpui::deferred`]; unlike it,
/// only when the control is on screen (its middle inside the area its
/// ancestors clip to, and it has a size), so a button scrolled out of a
/// list or folded away leaves no badge floating over the toolbar.
struct BadgeLayer {
    child: Option<AnyElement>,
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
        // `bounds` is the control's own box.
        if bounds.size.width <= px(1.)
            || bounds.size.height <= px(1.)
            || !window.content_mask().bounds.contains(&bounds.center())
        {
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

/// A badge as it is drawn, after the panes: its `frame` covers the control
/// (so its bounds are the control's), and its `chip` is laid out on its own
/// and put where [`place`] says, among the badges placed before it.
struct Placed {
    frame: AnyElement,
    chip: Option<AnyElement>,
    placement: Placement,
    /// The badge's name, so a badge drawn again replaces its own place.
    key: SharedString,
    window: AnyWindowHandle,
}

impl Element for Placed {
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
        (self.frame.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.frame.prepaint(window, cx);
        let Some(chip) = self.chip.as_mut() else {
            return;
        };
        let size = chip.layout_as_root(AvailableSpace::min_size(), window, cx);
        let area = window.viewport_size();
        let wanted = fitting(bounds, size, self.placement, area);
        let at = match cx.try_global::<ShortcutHints>() {
            Some(hints) => {
                let mut placed = hints.placed.borrow_mut();
                placed.retain(|(window, key, _)| !(*window == self.window && *key == self.key));
                let taken: Vec<Bounds<Pixels>> = placed
                    .iter()
                    .filter(|(window, _, _)| *window == self.window)
                    .map(|(_, _, bounds)| *bounds)
                    .collect();
                let at = place(wanted, &taken, area);
                placed.push((self.window, self.key.clone(), at));
                at
            }
            None => wanted,
        };
        chip.prepaint_at(at.origin, window, cx);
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
        self.frame.paint(window, cx);
        if let Some(chip) = self.chip.as_mut() {
            chip.paint(window, cx);
        }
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
    fn only_chords_with_the_primary_modifier_get_a_badge() {
        let primary = crate::keymap::display_keys("cmd-k");
        assert!(uses_primary(&primary));
        assert!(uses_primary(&crate::keymap::display_keys("cmd-shift-p")));
        assert!(!uses_primary("e"));
        assert!(!uses_primary("g i"));
        assert!(!uses_primary(""));
        if !cfg!(windows) {
            assert_eq!(label("⌘j"), "⌘J");
            assert_eq!(label("⌃⌘s"), "⌃⌘S");
            assert_eq!(label("⌘,"), "⌘,");
            assert_eq!(label("⌘1"), "⌘1");
        }
    }

    fn rect(x: f32, y: f32, w: f32, h: f32) -> Bounds<Pixels> {
        Bounds {
            origin: point(px(x), px(y)),
            size: gpui::size(px(w), px(h)),
        }
    }

    #[test]
    fn badges_sit_at_the_same_spot_of_their_control() {
        let control = rect(100., 10., 28., 28.);
        let chip = gpui::size(px(24.), CHIP_HEIGHT);
        let below = ideal(control, chip, Placement::Below);
        assert_eq!(below.center().x, control.center().x);
        assert_eq!(below.top(), control.bottom() - OVERLAP);
        let above = ideal(control, chip, Placement::Above);
        assert_eq!(above.bottom(), control.top() + OVERLAP);
        let row = rect(10., 100., 200., 28.);
        let trailing = ideal(row, chip, Placement::Trailing);
        assert_eq!(trailing.right(), row.right() - INSET);
        assert_eq!(trailing.center().y, row.center().y);
        // At the foot of the window a badge goes beside its control, or
        // over it where there is no room beside.
        let area = gpui::size(px(400.), px(300.));
        let foot = rect(100., 270., 22., 22.);
        let beside = fitting(foot, chip, Placement::Below, area);
        assert_eq!(beside.left(), foot.right() + GAP);
        assert_eq!(beside.center().y, foot.center().y);
        let corner = rect(372., 270., 22., 22.);
        let flipped = fitting(corner, chip, Placement::Below, area);
        assert!(flipped.bottom() <= corner.top() + OVERLAP);
    }

    #[test]
    fn a_badge_keeps_clear_of_the_others_and_inside_the_window() {
        let area = gpui::size(px(400.), px(300.));
        let size = gpui::size(px(30.), CHIP_HEIGHT);
        let first = place(rect(100., 40., 30., 18.), &[], area);
        assert_eq!(first, rect(100., 40., 30., 18.));
        // Wanted where the first is: moved the least, beside it.
        let second = place(rect(110., 40., 30., 18.), &[first], area);
        assert!(!second.dilate(GAP / 2.).intersects(&first.dilate(GAP / 2.)));
        assert_eq!(second.origin.y, px(40.));
        assert_eq!(second.left(), first.right() + GAP);
        // A third between them goes wherever is nearest and free.
        let third = place(rect(105., 40., 30., 18.), &[first, second], area);
        for other in [first, second] {
            assert!(!third.intersects(&other));
        }
        // Past the right edge: pulled back in.
        let edge = place(
            Bounds {
                origin: point(px(390.), px(-10.)),
                size,
            },
            &[],
            area,
        );
        assert_eq!(edge.right(), area.width - EDGE);
        assert_eq!(edge.top(), EDGE);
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
