//! A recipient line (To / Cc / Bcc): address chips followed by a text input
//! with contact completion from the local cache.
//!
//! Keyboard:
//!
//! | Key | Effect |
//! |-----|--------|
//! | typing | filters contacts (`MailStore::suggest_contacts`, off the UI thread) |
//! | `down` / `up` | move through the suggestions |
//! | `enter` | take the highlighted suggestion, else turn the typed text into a chip; on an empty line, move on |
//! | `tab` | same, then move to the next field |
//! | `,` `;` | finish the address typed so far |
//! | `backspace` on an empty input | remove the last chip |
//! | `escape` | close the suggestions (a second `escape` reaches the composer) |
//! | `cmd-shift-i` | the contact sheet of the highlighted suggestion, else of the last chip |
//! | `shift-f10` | the person menu of the highlighted suggestion, else of the last chip |
//!
//! Right-click a suggestion or a chip for the person's menu
//! (`ui::contact_menu`): Contact Details…, Add Note…, VIP, Hide from
//! Suggestions (this address only; the suggestions are looked up again),
//! Merge with…, Copy Address, and Remove on a chip. The suggestions stay on
//! screen while the menu is open, and every item acts on the address it was
//! opened on, not on a row index.
//!
//! Text that is not an address is never turned into a chip: it stays in the
//! input and the line is marked invalid, so nothing is silently dropped.

use super::draft_ops::parse_recipients;
use crate::keymap::{Cancel, ContactDetails, SelectNext, SelectPrev, ShowContextMenu};
use crate::state::AppState;
use crate::theme::{Theme, radius, space, text};
use crate::ui::components::modal::{popover, popover_panel};
use crate::ui::components::{Avatar, Chip, ContextMenu, ListRow};
use crate::ui::contact_menu;
use crate::ui::text_input::{self as ti, TextInput, TextInputEvent};
use gpui::{
    Anchor, AnyElement, App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    KeyDownEvent, MouseButton, MouseDownEvent, Pixels, Point, SharedString, Subscription, Task,
    Window, div, prelude::*, px,
};
use rumomail_core::Address;
use rumomail_core::query::AccountScope;

/// How many contacts the popover offers.
pub const MAX_SUGGESTIONS: u32 = 6;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecipientEvent {
    /// Chips or the typed text changed.
    Changed,
    /// `enter` on an empty input: the user is done with this line.
    Advance,
}

pub struct RecipientField {
    label: SharedString,
    chips: Vec<Address>,
    input: Entity<TextInput>,
    suggestions: Vec<Address>,
    highlighted: usize,
    open: bool,
    generation: u64,
    /// The input text we last reacted to or set ourselves. `set_text`
    /// reports a change like typing does (after this update finishes), so
    /// this is how our own edits are told apart from the user's.
    seen_text: String,
    /// The person menu opened on a suggestion or chip. While it is open
    /// the suggestions stay drawn and a blur does not commit the typing.
    menu: Option<(Entity<ContextMenu>, Subscription)>,
    /// Where the suggestions and the field were last drawn (window
    /// coordinates), for a menu opened from the keyboard.
    popover_bounds: std::rc::Rc<std::cell::Cell<Option<gpui::Bounds<Pixels>>>>,
    field_bounds: std::rc::Rc<std::cell::Cell<Option<gpui::Bounds<Pixels>>>>,
    _lookup: Task<()>,
    _subscriptions: Vec<Subscription>,
}

/// `Name <address>`, or the bare address.
fn spoken_address(address: &Address) -> String {
    match &address.name {
        Some(name) if !name.is_empty() => format!("{name} <{}>", address.email),
        _ => address.email.clone(),
    }
}

impl EventEmitter<RecipientEvent> for RecipientField {}

impl Focusable for RecipientField {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl RecipientField {
    pub fn new(
        label: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let label: SharedString = label.into();
        let input = cx.new(|cx| TextInput::single_line(window, cx).labelled(label.clone()));
        let subscription = cx.subscribe(&input, Self::on_input_event);
        Self {
            label,
            chips: Vec::new(),
            input,
            suggestions: Vec::new(),
            highlighted: 0,
            open: false,
            generation: 0,
            seen_text: String::new(),
            menu: None,
            popover_bounds: Default::default(),
            field_bounds: Default::default(),
            _lookup: Task::ready(()),
            _subscriptions: vec![subscription],
        }
    }

    // ---- reading ----

    /// The committed addresses (chips), in order.
    pub fn chips(&self) -> &[Address] {
        &self.chips
    }

    /// Text typed but not yet turned into a chip.
    pub fn pending_text<'a>(&self, cx: &'a App) -> &'a str {
        self.input.read(cx).text()
    }

    pub fn is_empty(&self, cx: &App) -> bool {
        self.chips.is_empty() && self.pending_text(cx).trim().is_empty()
    }

    /// Chips plus whatever in the typed text is an address, and the typed
    /// pieces that are not.
    pub fn resolve(&self, cx: &App) -> (Vec<Address>, Vec<String>) {
        let (typed, bad) = parse_recipients(self.pending_text(cx));
        let mut all = self.chips.clone();
        for address in typed {
            push_unique(&mut all, address);
        }
        (all, bad)
    }

    /// The contacts currently offered (empty when the popover is closed).
    pub fn suggestions(&self) -> &[Address] {
        if self.open { &self.suggestions } else { &[] }
    }

    pub fn highlighted(&self) -> usize {
        self.highlighted
    }

    pub fn input(&self) -> &Entity<TextInput> {
        &self.input
    }

    /// The open person menu (tests).
    pub fn menu(&self) -> Option<&Entity<ContextMenu>> {
        self.menu.as_ref().map(|(menu, _)| menu)
    }

    // ---- the person menu ----

    /// Open the person menu of `address` at `position`. `chip`: the index
    /// of the chip it was opened on (adds "Remove").
    pub fn open_menu(
        &mut self,
        address: Address,
        chip: Option<usize>,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entity = cx.entity();
        let vip = crate::ui::thread_list::views::MailViews::try_global(cx)
            .is_some_and(|views| views.read(cx).is_vip(&address.email));
        let person = contact_menu::Person {
            email: address.email.clone(),
            name: address.display().to_owned(),
            vip,
            hidden: false,
        };
        let after_hide: contact_menu::Then = {
            let entity = entity.clone();
            std::rc::Rc::new(move |_, cx| {
                entity.update(cx, |this, cx| this.lookup(cx));
            })
        };
        let remove: Option<contact_menu::Then> = chip.map(|_| {
            let entity = entity.clone();
            let email = address.email.clone();
            std::rc::Rc::new(move |_: &mut Window, cx: &mut App| {
                entity.update(cx, |this, cx| {
                    // By address: the chips may have changed meanwhile.
                    if let Some(index) = this.chips.iter().position(|a| a.same_mailbox(&email)) {
                        this.remove(index, cx);
                    }
                });
            }) as contact_menu::Then
        });
        let options = contact_menu::Options {
            // The composer covers the list.
            conversations: false,
            after_hide: chip.is_none().then_some(after_hide),
            remove,
        };
        let menu = ContextMenu::build(position, window, cx, move |menu| {
            contact_menu::items(menu, person, options)
        });
        let subscription = cx.subscribe(&menu, |this, _, _: &DismissEvent, cx| {
            this.menu = None;
            cx.notify();
        });
        self.menu = Some((menu, subscription));
        cx.notify();
    }

    /// `shift-f10`: the person menu of the highlighted suggestion (beside
    /// its row), else of the last chip.
    fn on_show_menu(&mut self, _: &ShowContextMenu, window: &mut Window, cx: &mut Context<Self>) {
        let row_height = Theme::get(cx).compact_row_height;
        let (address, chip, position) = if self.open && !self.suggestions.is_empty() {
            let Some(address) = self.suggestions.get(self.highlighted).cloned() else {
                return;
            };
            let position = self
                .popover_bounds
                .get()
                .map(|b| {
                    gpui::point(
                        b.left() + px(200.),
                        b.top() + px(4.) + row_height * (self.highlighted as f32 + 1.),
                    )
                })
                .or_else(|| self.field_bounds.get().map(|b| b.bottom_left()))
                .unwrap_or_default();
            (address, None, position)
        } else if let Some(address) = self.chips.last().cloned() {
            let position = self
                .field_bounds
                .get()
                .map(|b| gpui::point(b.left() + px(60.), b.bottom()))
                .unwrap_or_default();
            (address, Some(self.chips.len() - 1), position)
        } else {
            return;
        };
        cx.stop_propagation();
        self.open_menu(address, chip, position, window, cx);
    }

    /// `cmd-shift-i`: the sheet of the highlighted suggestion, else of the
    /// last chip.
    fn on_contact_details(
        &mut self,
        _: &ContactDetails,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let address = if self.open && !self.suggestions.is_empty() {
            self.suggestions.get(self.highlighted).cloned()
        } else {
            self.chips.last().cloned()
        };
        let Some(address) = address else {
            // Nobody here: the shell finds someone else.
            return;
        };
        cx.stop_propagation();
        crate::ui::contact_sheet::open(
            &address.email,
            Some(address.display()),
            crate::ui::contact_sheet::Start::Details,
            window,
            cx,
        );
    }

    // ---- changing ----

    /// Replace the chips (filling the field from a draft). Clears typed text.
    pub fn set_addresses(&mut self, addresses: &[Address], cx: &mut Context<Self>) {
        self.chips.clear();
        for address in addresses {
            push_unique(&mut self.chips, address.clone());
        }
        self.set_input_text("", cx);
        self.close_suggestions(cx);
        cx.notify();
    }

    pub fn add(&mut self, address: Address, cx: &mut Context<Self>) {
        if push_unique(&mut self.chips, address) {
            cx.emit(RecipientEvent::Changed);
            cx.notify();
        }
    }

    pub fn remove(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.chips.len() {
            self.chips.remove(index);
            cx.emit(RecipientEvent::Changed);
            cx.notify();
        }
    }

    /// Turn the typed text into chips. Pieces that are not addresses stay in
    /// the input; returns them.
    pub fn commit_pending(&mut self, cx: &mut Context<Self>) -> Vec<String> {
        let typed = self.pending_text(cx).to_owned();
        if typed.trim().is_empty() {
            if !typed.is_empty() {
                self.set_input_text("", cx);
            }
            return Vec::new();
        }
        let (addresses, bad) = parse_recipients(&typed);
        let mut changed = false;
        for address in addresses {
            changed |= push_unique(&mut self.chips, address);
        }
        let rest = bad.join(", ");
        if rest != typed {
            self.set_input_text(&rest, cx);
            changed = true;
        }
        self.close_suggestions(cx);
        if changed {
            cx.emit(RecipientEvent::Changed);
            cx.notify();
        }
        bad
    }

    fn set_input_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.seen_text = text.to_owned();
        self.input.update(cx, |input, cx| input.set_text(text, cx));
    }

    fn close_suggestions(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        self._lookup = Task::ready(());
        if self.open || !self.suggestions.is_empty() {
            self.open = false;
            self.suggestions.clear();
            self.highlighted = 0;
            cx.notify();
        }
    }

    fn accept(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(address) = self.suggestions.get(index).cloned() else {
            return;
        };
        // Everything before the last separator was typed in full; keep it.
        let typed = self.pending_text(cx).to_owned();
        let head = typed
            .rfind([',', ';'])
            .map(|at| typed[..at].to_owned())
            .unwrap_or_default();
        let (addresses, bad) = parse_recipients(&head);
        for earlier in addresses {
            push_unique(&mut self.chips, earlier);
        }
        push_unique(&mut self.chips, address);
        self.set_input_text(&bad.join(", "), cx);
        self.close_suggestions(cx);
        cx.emit(RecipientEvent::Changed);
        cx.notify();
    }

    fn move_highlight(&mut self, delta: isize, cx: &mut Context<Self>) -> bool {
        if !self.open || self.suggestions.is_empty() {
            return false;
        }
        let count = self.suggestions.len() as isize;
        self.highlighted = (self.highlighted as isize + delta).rem_euclid(count) as usize;
        // Keyboard focus stays in the field; say which suggestion is marked.
        if let Some(address) = self.suggestions.get(self.highlighted) {
            crate::ui::a11y::announce(spoken_address(address), cx);
        }
        cx.notify();
        true
    }

    // ---- events ----

    fn on_input_event(
        &mut self,
        _input: Entity<TextInput>,
        event: &TextInputEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            TextInputEvent::Changed => self.on_typed(cx),
            // A person menu took the keyboard: the typing is not done.
            TextInputEvent::Blurred if self.menu.is_some() => {}
            TextInputEvent::Blurred => {
                self.commit_pending(cx);
            }
            _ => {}
        }
    }

    fn on_typed(&mut self, cx: &mut Context<Self>) {
        let typed = self.pending_text(cx).to_owned();
        if typed == self.seen_text {
            return;
        }
        self.seen_text = typed.clone();
        // A separator finishes the address before it.
        if let Some(at) = typed.rfind([',', ';']) {
            let (head, tail) = typed.split_at(at);
            let tail = tail[1..].trim_start().to_owned();
            let (addresses, bad) = parse_recipients(head);
            for address in addresses {
                push_unique(&mut self.chips, address);
            }
            let rest = if bad.is_empty() {
                tail
            } else {
                format!("{}, {tail}", bad.join(", "))
            };
            if rest != typed {
                self.set_input_text(&rest, cx);
            }
        }
        cx.emit(RecipientEvent::Changed);
        cx.notify();
        self.lookup(cx);
    }

    /// Ask the cache for contacts matching the word being typed.
    fn lookup(&mut self, cx: &mut Context<Self>) {
        let typed = self.pending_text(cx);
        let prefix = typed
            .rsplit([',', ';'])
            .next()
            .unwrap_or_default()
            .trim()
            .to_owned();
        if prefix.is_empty() {
            self.close_suggestions(cx);
            return;
        }
        self.generation += 1;
        let generation = self.generation;
        let store = AppState::store(cx);
        let taken: Vec<String> = self.chips.iter().map(|a| a.email.to_lowercase()).collect();
        self._lookup = cx.spawn(async move |this, cx| {
            let found = cx
                .background_spawn(async move {
                    // Ask for a few extra: some may already be chips.
                    let limit = MAX_SUGGESTIONS + taken.len().min(12) as u32;
                    let mut found = store
                        .suggest_contacts(AccountScope::All, &prefix, limit)
                        .unwrap_or_default();
                    found.retain(|a| !taken.contains(&a.email.to_lowercase()));
                    found.truncate(MAX_SUGGESTIONS as usize);
                    found
                })
                .await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.open = !found.is_empty();
                this.suggestions = found;
                this.highlighted = 0;
                cx.notify();
            })
            .ok();
        });
    }

    fn on_backspace(&mut self, _: &ti::Backspace, _: &mut Window, cx: &mut Context<Self>) {
        if self.pending_text(cx).is_empty() && !self.chips.is_empty() {
            self.chips.pop();
            cx.emit(RecipientEvent::Changed);
            cx.notify();
            cx.stop_propagation();
        }
    }

    fn on_submit(&mut self, _: &ti::Submit, _: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if self.open && !self.suggestions.is_empty() {
            self.accept(self.highlighted, cx);
        } else if self.pending_text(cx).trim().is_empty() {
            cx.emit(RecipientEvent::Advance);
        } else {
            self.commit_pending(cx);
        }
    }

    /// `tab`: finish what was typed, then let the input move focus on.
    fn on_tab(&mut self, _: &ti::FocusNextField, _: &mut Window, cx: &mut Context<Self>) {
        if self.open && !self.suggestions.is_empty() {
            self.accept(self.highlighted, cx);
        } else {
            self.commit_pending(cx);
        }
    }

    fn on_cancel(&mut self, _: &Cancel, _: &mut Window, cx: &mut Context<Self>) {
        if self.open {
            self.close_suggestions(cx);
            cx.stop_propagation();
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.modifiers.modified() {
            return;
        }
        let moved = match event.keystroke.key.as_str() {
            "down" => self.move_highlight(1, cx),
            "up" => self.move_highlight(-1, cx),
            _ => false,
        };
        if moved {
            cx.stop_propagation();
        }
    }
}

/// Append unless the mailbox is already listed. Returns whether it was added.
fn push_unique(list: &mut Vec<Address>, address: Address) -> bool {
    if list.iter().any(|a| a.same_mailbox(&address.email)) {
        false
    } else {
        list.push(address);
        true
    }
}

impl Render for RecipientField {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let focus = self.input.focus_handle(cx);
        let focused = focus.is_focused(window);
        let (_, bad) = parse_recipients(self.pending_text(cx));
        // Only complain once the user has moved on or typed a separator.
        let invalid = !bad.is_empty() && !focused && self.menu.is_none();
        let entity = cx.entity();
        let chips: Vec<AnyElement> = self
            .chips
            .iter()
            .enumerate()
            .map(|(index, address)| {
                let remove = entity.clone();
                let menu = entity.clone();
                let target = address.clone();
                div()
                    .id(("recipient-chip", index))
                    .flex_none()
                    .on_mouse_down(
                        MouseButton::Right,
                        move |event: &MouseDownEvent, window, cx| {
                            window.prevent_default();
                            cx.stop_propagation();
                            let target = target.clone();
                            menu.update(cx, |this, cx| {
                                this.open_menu(target, Some(index), event.position, window, cx);
                            });
                        },
                    )
                    .child(Chip::new(address.display().to_owned()).on_remove(
                        ("recipient-remove", index),
                        move |_, _, cx| {
                            remove.update(cx, |this, cx| this.remove(index, cx));
                        },
                    ))
                    .into_any_element()
            })
            .collect();
        // Drawn while the input has the keyboard, and while a person menu
        // opened on a suggestion has it.
        let shown = self.open && (focused || self.menu.is_some()) && !self.suggestions.is_empty();
        let suggestions = shown.then(|| {
            let rows = self.suggestions.iter().enumerate().map(|(index, address)| {
                let entity = entity.clone();
                let menu = entity.clone();
                let target = address.clone();
                let row = ListRow::new(("recipient-suggestion", index))
                    .selected(index == self.highlighted)
                    .label(spoken_address(address))
                    .pane_focused(true)
                    .leading(
                        Avatar::new(address.display().to_owned())
                            .email(address.email.clone())
                            .slot(rumomail_avatars::AvatarSlot::Chip)
                            .size(px(18.)),
                    )
                    .on_click(move |_, _, cx| {
                        entity.update(cx, |this, cx| this.accept(index, cx));
                    })
                    .child(
                        div()
                            .flex()
                            .min_w_0()
                            .gap(space::S2)
                            .child(div().flex_none().child(address.display().to_owned()))
                            .when(address.name.is_some(), |el| {
                                el.child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_color(theme.text_faint)
                                        .child(address.email.clone()),
                                )
                            }),
                    );
                // Right click: the person's menu, about this address.
                div()
                    .id(("recipient-suggestion-menu", index))
                    .on_mouse_down(
                        MouseButton::Right,
                        move |event: &MouseDownEvent, window, cx| {
                            window.prevent_default();
                            cx.stop_propagation();
                            let target = target.clone();
                            menu.update(cx, |this, cx| {
                                this.open_menu(target, None, event.position, window, cx);
                            });
                        },
                    )
                    .child(row)
            });
            let bounds = self.popover_bounds.clone();
            div().absolute().top_full().left(px(44.)).child(popover(
                Anchor::TopLeft,
                popover_panel(cx)
                    .w(px(380.))
                    .child(
                        gpui::canvas(move |b, _, _| bounds.set(Some(b)), |_, _, _, _| {})
                            .absolute()
                            .size_full(),
                    )
                    // Clicking a row must not blur the input first (nor
                    // does a right click, which opens the person menu).
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        window.prevent_default();
                        cx.stop_propagation();
                    })
                    .on_mouse_down(MouseButton::Right, |_, window, cx| {
                        window.prevent_default();
                        cx.stop_propagation();
                    })
                    .children(rows),
            ))
        });
        // The addresses already entered are drawn as chips; the group's
        // name lists them.
        let entered = if self.chips.is_empty() {
            format!("{} recipients, none yet", self.label)
        } else {
            format!(
                "{} recipients: {}",
                self.label,
                self.chips
                    .iter()
                    .map(spoken_address)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        div()
            .id(("recipient-field", cx.entity_id()))
            .role(gpui::Role::Group)
            .aria_label(entered)
            .relative()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(space::S1)
            .min_h(theme.control_height)
            .py(space::S0_5)
            .text_size(text::BASE)
            .capture_action(cx.listener(Self::on_backspace))
            .capture_action(cx.listener(Self::on_submit))
            .capture_action(cx.listener(Self::on_tab))
            .capture_action(cx.listener(Self::on_cancel))
            .capture_action(cx.listener(Self::on_contact_details))
            .capture_action(cx.listener(Self::on_show_menu))
            .capture_action(cx.listener(|this, _: &SelectNext, _, cx| {
                if this.move_highlight(1, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &SelectPrev, _, cx| {
                if this.move_highlight(-1, cx) {
                    cx.stop_propagation();
                }
            }))
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                window.focus(&focus, cx);
            })
            .child(
                div()
                    .flex_none()
                    .w(px(52.))
                    .text_color(if invalid {
                        theme.danger
                    } else {
                        theme.text_faint
                    })
                    .child(self.label.clone()),
            )
            .children(chips)
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w(px(140.))
                    .h(px(22.))
                    .items_center()
                    .when(invalid, |el| {
                        el.px(space::S1)
                            .rounded(radius::SM)
                            .border_1()
                            .border_color(theme.danger)
                    })
                    .child(self.input.clone()),
            )
            .child({
                let bounds = self.field_bounds.clone();
                gpui::canvas(move |b, _, _| bounds.set(Some(b)), |_, _, _, _| {})
                    .absolute()
                    .size_full()
            })
            .children(suggestions)
            .children(self.menu.as_ref().map(|(menu, _)| menu.clone()))
    }
}
