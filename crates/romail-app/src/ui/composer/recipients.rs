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
//!
//! Text that is not an address is never turned into a chip: it stays in the
//! input and the line is marked invalid, so nothing is silently dropped.

use super::draft_ops::parse_recipients;
use crate::keymap::{Cancel, SelectNext, SelectPrev};
use crate::state::AppState;
use crate::theme::{Theme, radius, space, text};
use crate::ui::components::modal::{popover, popover_panel};
use crate::ui::components::{Avatar, Chip, ListRow};
use crate::ui::text_input::{self as ti, TextInput, TextInputEvent};
use gpui::{
    Anchor, AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent,
    MouseButton, SharedString, Subscription, Task, Window, div, prelude::*, px,
};
use romail_core::Address;
use romail_core::query::AccountScope;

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
        let invalid = !bad.is_empty() && !focused;
        let entity = cx.entity();
        let chips: Vec<AnyElement> = self
            .chips
            .iter()
            .enumerate()
            .map(|(index, address)| {
                let entity = entity.clone();
                Chip::new(address.display().to_owned())
                    .on_remove(("recipient-remove", index), move |_, _, cx| {
                        entity.update(cx, |this, cx| this.remove(index, cx));
                    })
                    .into_any_element()
            })
            .collect();
        let suggestions = (self.open && focused && !self.suggestions.is_empty()).then(|| {
            let rows = self.suggestions.iter().enumerate().map(|(index, address)| {
                let entity = entity.clone();
                ListRow::new(("recipient-suggestion", index))
                    .selected(index == self.highlighted)
                    .label(spoken_address(address))
                    .pane_focused(true)
                    .leading(
                        Avatar::new(address.display().to_owned())
                            .email(address.email.clone())
                            .slot(romail_avatars::AvatarSlot::Chip)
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
                    )
            });
            div().absolute().top_full().left(px(44.)).child(popover(
                Anchor::TopLeft,
                popover_panel(cx)
                    .w(px(380.))
                    // Clicking a row must not blur the input first.
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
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
            .children(suggestions)
    }
}
