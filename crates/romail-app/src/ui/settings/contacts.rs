//! Contacts: the people you exchange mail with, ranked by how often you
//! write to them, filtered as you type.
//!
//! Keyboard: type to filter, `up`/`down` move, `enter` shows every
//! conversation with the person, `cmd-enter` writes to them, `cmd-r`
//! changes the order, `cmd-shift-a` includes newsletters and other
//! automated senders, `escape` closes. Opened with `g c` (`settings::chrome`).
//!
//! Each keystroke supersedes the previous lookup, so a slow answer for an
//! earlier filter never replaces a newer one.

use crate::format;
use crate::keymap::{Cancel, SelectNext, SelectPrev, display_keys};
use crate::state::{AppState, Mailbox};
use crate::theme::{Theme, radius, space, text};
use crate::ui::components::{Avatar, Button, KeyHint, ModalFrame};
use crate::ui::composer::ComposeIntent;
use crate::ui::help::local::with_shell;
use crate::ui::text_input::{TextField, TextInput, TextInputEvent};
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, FontWeight,
    KeyDownEvent, ScrollHandle, Subscription, Window, div, prelude::*, px,
};
use romail_core::cancel::Supersede;
use romail_core::contacts::{Contact, ContactOrder, ContactQuery};
use romail_core::{Address, Timestamp};
use std::sync::Arc;

/// Contacts listed at most.
pub const LIMIT: u32 = 200;

fn order_title(order: ContactOrder) -> &'static str {
    match order {
        ContactOrder::Frequency => "Most written to",
        ContactOrder::Recent => "Most recent",
        ContactOrder::Name => "By name",
    }
}

/// "12 sent · 30 received".
pub fn counts_text(contact: &Contact) -> String {
    format!(
        "{} sent · {} received",
        contact.sent_count, contact.received_count
    )
}

pub struct Contacts {
    mailbox: Entity<Mailbox>,
    input: Entity<TextInput>,
    contacts: Vec<Contact>,
    loaded: bool,
    selected: usize,
    order: ContactOrder,
    include_automated: bool,
    supersede: Arc<Supersede>,
    scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DismissEvent> for Contacts {}

impl Focusable for Contacts {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl Contacts {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mailbox = AppState::mailbox(cx);
        let input = cx
            .new(|cx| TextInput::single_line(window, cx).placeholder("Filter by name or address"));
        let subscriptions = vec![cx.subscribe_in(
            &input,
            window,
            |this, _, event: &TextInputEvent, window, cx| match event {
                TextInputEvent::Changed => {
                    this.selected = 0;
                    this.reload(cx);
                }
                TextInputEvent::Submitted => this.show_threads(window, cx),
                _ => {}
            },
        )];
        cx.on_release(|this, _| this.supersede.cancel()).detach();
        let mut this = Self {
            mailbox,
            input,
            contacts: Vec::new(),
            loaded: false,
            selected: 0,
            order: ContactOrder::Frequency,
            include_automated: false,
            supersede: Arc::new(Supersede::new()),
            scroll: ScrollHandle::new(),
            _subscriptions: subscriptions,
        };
        this.reload(cx);
        this
    }

    pub fn contacts(&self) -> &[Contact] {
        &self.contacts
    }
    pub fn selected(&self) -> Option<&Contact> {
        self.contacts.get(self.selected)
    }
    pub fn is_loaded(&self) -> bool {
        self.loaded
    }
    pub fn order(&self) -> ContactOrder {
        self.order
    }
    pub fn input(&self) -> &Entity<TextInput> {
        &self.input
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        let store = AppState::store(cx);
        let query = ContactQuery {
            scope: self.mailbox.read(cx).scope(),
            filter: self.input.read(cx).text().trim().to_owned(),
            order: self.order,
            include_automated: self.include_automated,
            limit: LIMIT,
            offset: 0,
        };
        let run = self.supersede.begin();
        let supersede = self.supersede.clone();
        cx.spawn(async move |this, cx| {
            let found = cx
                .background_spawn(async move { store.list_contacts(&query) })
                .await;
            this.update(cx, |this, cx| {
                // A newer filter was typed while this one was read.
                if !supersede.is_current(&run) {
                    return;
                }
                this.contacts = found.unwrap_or_default();
                this.loaded = true;
                this.selected = this.selected.min(this.contacts.len().saturating_sub(1));
                this.scroll.scroll_to_item(this.selected);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.contacts.is_empty() {
            return;
        }
        let last = self.contacts.len() as isize - 1;
        self.selected = (self.selected as isize + delta).clamp(0, last) as usize;
        self.scroll.scroll_to_item(self.selected);
        cx.notify();
    }

    /// Show every conversation with the selected person in the list.
    pub fn show_threads(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let Some(contact) = self.selected().cloned() else {
            return;
        };
        self.mailbox.update(cx, |mailbox, cx| {
            let query = contact.thread_query(mailbox.scope());
            mailbox.set_query(query, cx);
        });
        cx.emit(DismissEvent);
    }

    /// Start a message to the selected person.
    pub fn compose_to(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(contact) = self.selected().cloned() else {
            return;
        };
        let mailbox = self.mailbox.read(cx);
        // From the account in view if the person is known there, else from
        // an account that knows them, else the default.
        let scoped = mailbox.current_account().map(|a| a.id);
        let account = scoped
            .filter(|id| contact.accounts.contains(id))
            .or_else(|| {
                contact
                    .accounts
                    .iter()
                    .copied()
                    .find(|id| mailbox.account(*id).is_some())
            })
            .or_else(|| mailbox.default_account().map(|a| a.id));
        let Some(account) = account else {
            return;
        };
        let to = Address {
            name: contact.name.clone(),
            email: contact.email.clone(),
        };
        cx.emit(DismissEvent);
        with_shell(window, cx, move |shell, window, cx| {
            shell.open_composer(
                ComposeIntent::Prefilled {
                    account,
                    to: vec![to],
                    cc: Vec::new(),
                    subject: String::new(),
                    body: String::new(),
                },
                window,
                cx,
            );
        });
    }

    fn cycle_order(&mut self, cx: &mut Context<Self>) {
        self.order = match self.order {
            ContactOrder::Frequency => ContactOrder::Recent,
            ContactOrder::Recent => ContactOrder::Name,
            ContactOrder::Name => ContactOrder::Frequency,
        };
        self.selected = 0;
        self.reload(cx);
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        match event.keystroke.key.as_str() {
            "down" => self.step(1, cx),
            "up" => self.step(-1, cx),
            "n" if modifiers.control => self.step(1, cx),
            "p" if modifiers.control => self.step(-1, cx),
            "enter" if modifiers.platform => self.compose_to(window, cx),
            "r" if modifiers.platform => self.cycle_order(cx),
            "a" if modifiers.platform && modifiers.shift => {
                self.include_automated = !self.include_automated;
                self.selected = 0;
                self.reload(cx);
            }
            _ => return,
        }
        cx.stop_propagation();
    }
}

impl Render for Contacts {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let now = Timestamp::now();
        let filter = self.input.read(cx).text().trim().to_owned();
        let list = if !self.loaded {
            div()
                .p(space::S4)
                .text_color(theme.text_muted)
                .child("Loading…")
                .into_any_element()
        } else if self.contacts.is_empty() {
            div()
                .p(space::S4)
                .text_color(theme.text_muted)
                .child(if filter.is_empty() {
                    "Nobody yet. People appear here as mail is downloaded.".to_owned()
                } else {
                    format!("Nobody matches \"{filter}\".")
                })
                .into_any_element()
        } else {
            div()
                .id("contacts-list")
                .flex()
                .flex_col()
                .max_h(px(400.))
                .overflow_y_scroll()
                .track_scroll(&self.scroll)
                .children(self.contacts.iter().enumerate().map(|(index, contact)| {
                    let selected = index == self.selected;
                    div()
                        .id(("contact", index))
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(space::S3)
                        .px(space::S3)
                        .py(space::S2)
                        .rounded(radius::MD)
                        .when(selected, |el| el.bg(theme.selection))
                        .hover(|el| el.bg(theme.surface_hover))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.selected = index;
                            this.show_threads(window, cx);
                        }))
                        .child(Avatar::new(contact.display().to_owned()).size(px(26.)))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .truncate()
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(contact.display().to_owned()),
                                )
                                .when(contact.name.is_some(), |el| {
                                    el.child(
                                        div()
                                            .truncate()
                                            .text_size(text::SM)
                                            .text_color(theme.text_muted)
                                            .child(contact.email.clone()),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .items_end()
                                .text_size(text::XS)
                                .text_color(theme.text_faint)
                                .child(counts_text(contact))
                                .child(format::list_date(contact.last_seen, now)),
                        )
                }))
                .into_any_element()
        };
        let footer = div()
            .flex()
            .flex_1()
            .items_center()
            .gap(space::S2)
            .child(
                Button::new("contacts-order", order_title(self.order))
                    .key(display_keys("cmd-r"))
                    .on_click(cx.listener(|this, _, _, cx| this.cycle_order(cx))),
            )
            .child(
                Button::new("contacts-automated", "Automated senders")
                    .selected(self.include_automated)
                    .key(display_keys("cmd-shift-a"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.include_automated = !this.include_automated;
                        this.selected = 0;
                        this.reload(cx);
                    })),
            )
            .child(div().flex_1())
            .child(KeyHint::new(display_keys("escape")).subtle())
            .child(
                Button::new("contacts-compose", "Write")
                    .key(display_keys("cmd-enter"))
                    .disabled(self.contacts.is_empty())
                    .on_click(cx.listener(|this, _, window, cx| this.compose_to(window, cx))),
            )
            .child(
                Button::new("contacts-threads", "Conversations")
                    .primary()
                    .key(display_keys("enter"))
                    .disabled(self.contacts.is_empty())
                    .on_click(cx.listener(|this, _, window, cx| this.show_threads(window, cx))),
            );
        div()
            .id("contacts")
            .key_context("Contacts Modal")
            .on_action(cx.listener(|_, _: &Cancel, _, cx| cx.emit(DismissEvent)))
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.step(1, cx)))
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.step(-1, cx)))
            .on_key_down(cx.listener(Self::on_key_down))
            .child(
                ModalFrame::new()
                    .title("Contacts")
                    .width(px(600.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(space::S2)
                            .text_size(text::BASE)
                            .text_color(theme.text)
                            .child(TextField::new(&self.input))
                            .child(list),
                    )
                    .footer(footer),
            )
    }
}
