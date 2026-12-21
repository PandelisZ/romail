//! **(Round 4, A6)** Context menus: a glass panel anchored at the pointer,
//! keyboard-navigable, every item showing its shortcut, read as a menu by
//! VoiceOver. Owner of the look: motion; the menus' contents belong to the
//! views that open them (thread rows, sidebar labels, attachments, links).
//!
//! ```text
//! // On right click (the view keeps the menu while it is open):
//! .on_mouse_down(MouseButton::Right, cx.listener(|this, event: &MouseDownEvent, window, cx| {
//!     let menu = ContextMenu::build(event.position, window, cx, |menu| {
//!         menu.item(MenuItem::new("Archive").icon(IconName::Archive).keys("e").action(Box::new(Archive)))
//!             .item(MenuItem::new("Snooze…").icon(IconName::Clock).keys("h").action(Box::new(SnoozeThread)))
//!             .separator()
//!             .item(MenuItem::new("Delete").icon(IconName::Trash).danger().on_select(|window, cx| ..))
//!     });
//!     cx.subscribe(&menu, |this, _, _: &DismissEvent, cx| { this.menu = None; cx.notify() }).detach();
//!     this.menu = Some(menu);
//!     cx.notify();
//! }))
//! // In render, anywhere in the view's tree (it floats above everything):
//! .children(self.menu.clone())
//! ```
//!
//! Keys: `up`/`down` move (skipping separators and disabled items),
//! `enter` chooses, `escape` closes; a click chooses, a click outside
//! closes. Choosing closes the menu first, gives focus back to where it was
//! and then dispatches the item's action from there (so "Archive" acts on
//! the row the menu was opened on) or runs its handler.
//!
//! Motion: the panel springs open from the pointer (fades in, drops a few
//! points into place) with the glass light on it; the hovered or selected
//! item has the selection fill. Under Reduce Motion it simply appears.

use super::motion::{self, GlassOverlay, Presence, SpringConfig};
use super::{Icon, IconName, KeyHint};
use crate::keymap::{Cancel, Confirm, SelectNext, SelectPrev, context};
use crate::theme::{Theme, radius, space, text};
use gpui::{
    Action, AnyElement, App, Context, DismissEvent, EventEmitter, FocusHandle, Focusable,
    IntoElement, MouseButton, Pixels, Point, Render, Role, SharedString, Window, anchored,
    deferred, div, prelude::*, px,
};
use std::rc::Rc;

type Handler = Rc<dyn Fn(&mut Window, &mut App)>;

/// One choosable row.
pub struct MenuItem {
    label: SharedString,
    detail: Option<SharedString>,
    checked: bool,
    icon: Option<IconName>,
    keys: Option<SharedString>,
    action: Option<Box<dyn Action>>,
    handler: Option<Handler>,
    danger: bool,
    disabled: bool,
}

impl MenuItem {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            detail: None,
            checked: false,
            icon: None,
            keys: None,
            action: None,
            handler: None,
            danger: false,
            disabled: false,
        }
    }
    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }
    /// Secondary text after the label (an address), in the faint colour.
    pub fn detail(mut self, detail: impl Into<SharedString>) -> Self {
        self.detail = Some(detail.into());
        self
    }
    /// The current choice of a picker: drawn with a check mark (when it has
    /// no icon of its own) and highlighted when the menu opens.
    pub fn checked(mut self, checked: bool) -> Self {
        self.checked = checked;
        self
    }
    /// The shortcut, as keymap text (`"e"`, `"cmd-shift-l"`) or already in
    /// display form; shown as a key cap.
    pub fn keys(mut self, keys: impl Into<SharedString>) -> Self {
        self.keys = Some(keys.into());
        self
    }
    /// Dispatch this action (from where focus was when the menu opened).
    pub fn action(mut self, action: Box<dyn Action>) -> Self {
        self.action = Some(action);
        self
    }
    /// Run this when chosen (after the menu has closed).
    pub fn on_select(mut self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.handler = Some(Rc::new(handler));
        self
    }
    /// Destructive: drawn in the danger colour.
    pub fn danger(mut self) -> Self {
        self.danger = true;
        self
    }
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
}

/// What VoiceOver reads for an item: the label, its detail, whether it is
/// the current choice.
fn spoken(item: &MenuItem) -> SharedString {
    let mut out = item.label.to_string();
    if let Some(detail) = &item.detail {
        out.push_str(", ");
        out.push_str(detail);
    }
    if item.checked {
        out.push_str(", current");
    }
    out.into()
}

enum Entry {
    Item(MenuItem),
    Separator,
    Header(SharedString),
}

impl Entry {
    fn choosable(&self) -> bool {
        matches!(self, Entry::Item(item) if !item.disabled)
    }
}

/// The open menu. Create with [`ContextMenu::build`]; it focuses itself.
/// Emits `DismissEvent` when it closes (chosen or cancelled).
pub struct ContextMenu {
    entries: Vec<Entry>,
    selected: Option<usize>,
    position: Point<Pixels>,
    focus_handle: FocusHandle,
    previous_focus: Option<FocusHandle>,
    appear: Presence,
    started: bool,
    closed: bool,
}

impl EventEmitter<DismissEvent> for ContextMenu {}

impl Focusable for ContextMenu {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ContextMenu {
    /// Open a menu at `position` (window coordinates, usually the
    /// pointer), filled by `build`.
    pub fn build(
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut App,
        build: impl FnOnce(ContextMenu) -> ContextMenu,
    ) -> gpui::Entity<ContextMenu> {
        let previous_focus = window.focused(cx);
        let menu = cx.new(|cx| {
            build(ContextMenu {
                entries: Vec::new(),
                selected: None,
                position,
                focus_handle: cx.focus_handle(),
                previous_focus,
                appear: Presence::hidden(SpringConfig::LIQUID),
                started: false,
                closed: false,
            })
        });
        menu.update(cx, |menu, _| {
            menu.selected = menu.entries.iter().position(
                |entry| matches!(entry, Entry::Item(item) if item.checked && !item.disabled),
            );
        });
        let handle = menu.read(cx).focus_handle.clone();
        window.focus(&handle, cx);
        menu
    }

    pub fn item(mut self, item: MenuItem) -> Self {
        self.entries.push(Entry::Item(item));
        self
    }
    pub fn separator(mut self) -> Self {
        if !self.entries.is_empty() && !matches!(self.entries.last(), Some(Entry::Separator)) {
            self.entries.push(Entry::Separator);
        }
        self
    }
    /// A small heading over the items that follow.
    pub fn header(mut self, title: impl Into<SharedString>) -> Self {
        self.entries.push(Entry::Header(title.into()));
        self
    }

    // ---- reading (tests) ----

    /// Labels of the items, in order (separators and headers left out).
    pub fn labels(&self) -> Vec<SharedString> {
        self.entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Item(item) => Some(item.label.clone()),
                _ => None,
            })
            .collect()
    }
    /// The highlighted item's label.
    pub fn selected_label(&self) -> Option<SharedString> {
        match self.entries.get(self.selected?) {
            Some(Entry::Item(item)) => Some(item.label.clone()),
            _ => None,
        }
    }

    // ---- behaviour ----

    fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = self.entries.len() as isize;
        if count == 0 || !self.entries.iter().any(Entry::choosable) {
            return;
        }
        let mut at = match self.selected {
            Some(ix) => ix as isize,
            None if delta > 0 => -1,
            None => count,
        };
        loop {
            at = (at + delta).rem_euclid(count);
            if self.entries[at as usize].choosable() {
                break;
            }
        }
        self.selected = Some(at as usize);
        if let Some(label) = self.selected_label() {
            crate::ui::a11y::announce(label, cx);
        }
        cx.notify();
    }

    fn choose(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Entry::Item(item)) = self.entries.get(ix) else {
            return;
        };
        if item.disabled {
            return;
        }
        let action = item.action.as_ref().map(|action| action.boxed_clone());
        let handler = item.handler.clone();
        self.close(window, cx);
        window.defer(cx, move |window, cx| {
            if let Some(handler) = handler {
                handler(window, cx);
            }
            if let Some(action) = action {
                window.dispatch_action(action, cx);
            }
        });
    }

    /// Close without choosing; focus goes back to where it was.
    pub fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.closed {
            return;
        }
        self.closed = true;
        if let Some(previous) = self.previous_focus.take() {
            window.focus(&previous, cx);
        }
        cx.emit(DismissEvent);
    }
}

impl Render for ContextMenu {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let prefs = motion::prefs(cx);
        let now = motion::now(cx);
        if !self.started {
            self.started = true;
            self.appear.show(now);
        }
        if self.appear.advance(now, prefs.reduce_motion) {
            window.request_animation_frame();
        }
        let appear = self.appear.progress();
        let selection = theme.selection;
        let hover = theme.surface_hover;
        let count = self.entries.len();
        let rows: Vec<AnyElement> = self
            .entries
            .iter()
            .enumerate()
            .map(|(ix, entry)| match entry {
                Entry::Separator => div()
                    .flex_none()
                    .h(px(1.))
                    .mx(space::S2)
                    .my(space::S1)
                    .bg(theme.border_subtle)
                    .into_any_element(),
                Entry::Header(title) => div()
                    .flex()
                    .items_center()
                    .h(px(22.))
                    .px(space::S2)
                    .text_size(text::XS)
                    .text_color(theme.text_faint)
                    .child(title.clone())
                    .into_any_element(),
                Entry::Item(item) => {
                    let selected = self.selected == Some(ix);
                    let fg = if item.danger {
                        theme.danger
                    } else if selected {
                        theme.text
                    } else {
                        theme.text_muted
                    };
                    let keys = item.keys.clone().map(|keys| {
                        if keys.chars().any(|c| c.is_ascii_alphanumeric()) && keys.contains('-') {
                            SharedString::from(crate::keymap::display_keys(&keys))
                        } else {
                            keys
                        }
                    });
                    div()
                        .id(("context-menu-item", ix))
                        .role(Role::MenuItem)
                        .aria_label(spoken(item))
                        .aria_disabled(item.disabled)
                        .aria_position_in_set(ix + 1)
                        .aria_size_of_set(count)
                        .when_some(keys.clone(), |el, keys| el.aria_keyshortcuts(keys))
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(space::S2)
                        .h(theme.compact_row_height)
                        .px(space::S2)
                        .rounded(radius::MD)
                        .text_color(fg)
                        .when(selected, |el| el.bg(selection))
                        .when(item.disabled, |el| el.opacity(0.45))
                        .when(!item.disabled, |el| {
                            el.cursor_pointer()
                                .when(!selected, |el| el.hover(move |style| style.bg(hover)))
                                .on_mouse_move(cx.listener(move |this, _, _, cx| {
                                    if this.selected != Some(ix) {
                                        this.selected = Some(ix);
                                        cx.notify();
                                    }
                                }))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.choose(ix, window, cx);
                                }))
                        })
                        .child(
                            div()
                                .flex()
                                .flex_none()
                                .items_center()
                                .justify_center()
                                .size(px(16.))
                                .when_some(
                                    item.icon.or(item.checked.then_some(IconName::Check)),
                                    |el, icon| el.child(Icon::new(icon).size(px(14.)).color(fg)),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_1()
                                .min_w_0()
                                .items_center()
                                .gap(space::S1_5)
                                .child(div().flex_none().child(item.label.clone()))
                                .when_some(item.detail.clone(), |el, detail| {
                                    el.child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_size(text::SM)
                                            .text_color(theme.text_faint)
                                            .child(detail),
                                    )
                                }),
                        )
                        .when_some(keys, |el, keys| {
                            el.child(
                                div()
                                    .flex()
                                    .flex_none()
                                    .items_center()
                                    .child(KeyHint::new(keys).subtle()),
                            )
                        })
                        .into_any_element()
                }
            })
            .collect();

        let panel = super::glass::panel(cx)
            .id("context-menu")
            .role(Role::Menu)
            .aria_label("Menu")
            .track_focus(&self.focus_handle)
            .key_context(context::MODAL)
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.step(1, cx)))
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.step(-1, cx)))
            .on_action(cx.listener(|this, _: &Confirm, window, cx| {
                if let Some(ix) = this.selected {
                    this.choose(ix, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &Cancel, window, cx| this.close(window, cx)))
            .on_mouse_down_out(cx.listener(|this, _, window, cx| this.close(window, cx)))
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .relative()
            .top(px((1. - appear) * -6.))
            .opacity((appear * 1.7).clamp(0., 1.))
            .flex()
            .flex_col()
            .p(space::S1)
            .min_w(px(200.))
            .max_w(px(420.))
            .font_family(theme.font_ui.clone())
            .text_size(text::BASE)
            .occlude()
            .children(rows)
            .child(GlassOverlay::new(&theme, prefs, radius::PANEL).lift(1. - appear.min(1.)));

        deferred(
            anchored()
                .position(self.position)
                .snap_to_window_with_margin(px(8.))
                .child(panel),
        )
        .priority(2)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap;
    use gpui::{Entity, TestAppContext, VisualTestContext, actions, point};
    use std::cell::RefCell;

    actions!(context_menu_test, [Picked]);

    struct Host {
        menu: Option<Entity<ContextMenu>>,
        picked: Rc<RefCell<Vec<&'static str>>>,
        focus: FocusHandle,
    }

    impl Render for Host {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let picked = self.picked.clone();
            div()
                .size_full()
                .key_context(context::ROOT)
                .track_focus(&self.focus)
                .on_action(move |_: &Picked, _, _| picked.borrow_mut().push("action"))
                .children(self.menu.clone())
                .child("host")
        }
    }

    fn open(cx: &mut VisualTestContext, host: &Entity<Host>) -> Entity<ContextMenu> {
        let picked = host.read_with(cx, |host, _| host.picked.clone());
        let menu = host.update_in(cx, |host, window, cx| {
            window.focus(&host.focus, cx);
            let menu = ContextMenu::build(point(px(40.), px(40.)), window, cx, |menu| {
                menu.header("Conversation")
                    .item(
                        MenuItem::new("Archive")
                            .icon(IconName::Archive)
                            .keys("e")
                            .action(Box::new(Picked)),
                    )
                    .item(
                        MenuItem::new("Snooze…")
                            .icon(IconName::Clock)
                            .disabled(true),
                    )
                    .separator()
                    .item(
                        MenuItem::new("Delete")
                            .icon(IconName::Trash)
                            .danger()
                            .on_select(move |_, _| picked.borrow_mut().push("handler")),
                    )
            });
            cx.subscribe(&menu, |host: &mut Host, _, _: &DismissEvent, cx| {
                host.menu = None;
                cx.notify();
            })
            .detach();
            host.menu = Some(menu.clone());
            cx.notify();
            menu
        });
        cx.run_until_parked();
        menu
    }

    fn host(cx: &mut TestAppContext) -> (Entity<Host>, &mut VisualTestContext) {
        cx.update(|cx| {
            Theme::install(Theme::dark(), cx);
            keymap::bind_default_keys(cx);
        });
        cx.add_window_view(|_, cx| Host {
            menu: None,
            picked: Rc::default(),
            focus: cx.focus_handle(),
        })
    }

    #[gpui::test]
    fn keys_move_over_choosable_items_and_enter_dispatches_from_the_old_focus(
        cx: &mut TestAppContext,
    ) {
        let (host, cx) = host(cx);
        let menu = open(cx, &host);
        menu.read_with(cx, |menu, _| {
            assert_eq!(menu.labels(), ["Archive", "Snooze…", "Delete"]);
            assert_eq!(menu.selected_label(), None);
        });
        cx.simulate_keystrokes("down");
        menu.read_with(cx, |menu, _| {
            assert_eq!(menu.selected_label().as_deref(), Some("Archive"))
        });
        // The disabled item is skipped.
        cx.simulate_keystrokes("down");
        menu.read_with(cx, |menu, _| {
            assert_eq!(menu.selected_label().as_deref(), Some("Delete"))
        });
        cx.simulate_keystrokes("down");
        menu.read_with(cx, |menu, _| {
            assert_eq!(menu.selected_label().as_deref(), Some("Archive"))
        });
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        host.read_with(cx, |host, _| {
            assert!(host.menu.is_none(), "chosen: closed");
            assert_eq!(*host.picked.borrow(), ["action"]);
        });
        assert!(
            cx.update(|window, cx| host.read(cx).focus.is_focused(window)),
            "focus went back"
        );
    }

    #[gpui::test]
    fn escape_closes_and_handlers_run_on_click(cx: &mut TestAppContext) {
        let (host, cx) = host(cx);
        open(cx, &host);
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        host.read_with(cx, |host, _| {
            assert!(host.menu.is_none());
            assert!(host.picked.borrow().is_empty(), "nothing chosen");
        });
        let menu = open(cx, &host);
        menu.update_in(cx, |menu, window, cx| menu.choose(4, window, cx));
        cx.run_until_parked();
        host.read_with(cx, |host, _| assert_eq!(*host.picked.borrow(), ["handler"]));
    }
}
