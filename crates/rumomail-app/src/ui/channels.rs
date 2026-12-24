//! The channel dialog: set channels up, make or edit one, delete one.
//! Opened by the sidebar's Channels section, `NewChannel` and the menus.

use crate::keymap::{Cancel, Confirm, SelectNext, SelectPrev, context, display_keys};
use crate::state::AppState;
use crate::theme::{Theme, radius, space, text};
use crate::ui::a11y::Accessible as _;
use crate::ui::components::{Button, ModalFrame};
use crate::ui::settings::prefs;
use crate::ui::text_input::{TextField, TextInput, TextInputEvent};
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, SharedString,
    Subscription, Window, div, prelude::*, px,
};
use rumomail_core::channels::{Channel, ChannelSpec};
use rumomail_core::query::MailboxView;
use rumomail_core::{ChannelId, Error, Timestamp};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    /// Turn sorting on, or sort again: says what is sent where, and asks
    /// for which mail.
    SetUp,
    New,
    Edit(ChannelId),
    Delete(ChannelId),
}

pub struct ChannelDialog {
    focus_handle: FocusHandle,
    purpose: Purpose,
    /// The channel edited or deleted.
    channel: Option<Channel>,
    name: Entity<TextInput>,
    about: Entity<TextInput>,
    /// [`Purpose::SetUp`]: sort the mail that is there too.
    existing: bool,
    error: Option<SharedString>,
    busy: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DismissEvent> for ChannelDialog {}

impl Focusable for ChannelDialog {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self.purpose {
            Purpose::New => self.name.focus_handle(cx),
            // `#general` keeps its name.
            Purpose::Edit(_) if self.is_fallback() => self.about.focus_handle(cx),
            Purpose::Edit(_) => self.name.focus_handle(cx),
            Purpose::SetUp | Purpose::Delete(_) => self.focus_handle.clone(),
        }
    }
}

impl ChannelDialog {
    pub fn new(purpose: Purpose, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let channel = match purpose {
            Purpose::Edit(id) | Purpose::Delete(id) => {
                AppState::mailbox(cx).read(cx).channel(id).cloned()
            }
            Purpose::SetUp | Purpose::New => None,
        };
        let (name, about) = channel
            .as_ref()
            .map(|c| (c.name.clone(), c.description.clone()))
            .unwrap_or_default();
        let fixed_name = channel.as_ref().is_some_and(|c| c.fallback);
        let name = cx.new(|cx| {
            let mut input = TextInput::single_line(window, cx)
                .labelled("Name")
                .placeholder("travel")
                .with_text(name);
            input.set_disabled(fixed_name, cx);
            input
        });
        let about = cx.new(|cx| {
            TextInput::single_line(window, cx)
                .labelled("What belongs here")
                .placeholder("Flights, hotels and anything about a trip")
                .with_text(about)
        });
        let on_event = |this: &mut Self,
                        _: Entity<TextInput>,
                        event: &TextInputEvent,
                        cx: &mut Context<Self>| {
            match event {
                TextInputEvent::Submitted => this.confirm(cx),
                TextInputEvent::Changed => {
                    this.error = None;
                    cx.notify();
                }
                _ => {}
            }
        };
        let subscriptions = vec![
            cx.subscribe(&name, on_event),
            cx.subscribe(&about, on_event),
        ];
        Self {
            focus_handle: cx.focus_handle(),
            purpose,
            channel,
            name,
            about,
            existing: false,
            error: None,
            busy: false,
            _subscriptions: subscriptions,
        }
    }

    pub fn purpose(&self) -> Purpose {
        self.purpose
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Whether existing mail is to be sorted too.
    pub fn existing(&self) -> bool {
        self.existing
    }

    fn choose(&mut self, existing: bool, cx: &mut Context<Self>) {
        self.existing = existing;
        cx.notify();
    }

    fn is_fallback(&self) -> bool {
        self.channel.as_ref().is_some_and(|c| c.fallback)
    }

    fn confirm(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        let service = AppState::service(cx);
        let purpose = self.purpose;
        let existing = self.existing;
        let spec = ChannelSpec {
            name: self.name.read(cx).text().to_owned(),
            description: self.about.read(cx).text().to_owned(),
        };
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    match purpose {
                        Purpose::SetUp => service
                            .ensure_starter_channels()
                            .and_then(|()| match existing {
                                true => service.unfile_sorted(),
                                false => Ok(()),
                            })
                            .map(|()| None),
                        Purpose::New => service.create_channel(&spec).map(|c| Some(c.id)),
                        Purpose::Edit(id) => service.update_channel(id, &spec).map(|_| None),
                        Purpose::Delete(id) => service.delete_channel(id).map(|()| None),
                    }
                })
                .await;
            this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(created) => {
                        if purpose == Purpose::SetUp {
                            prefs::update_config(cx, |c| {
                                c.channels.enabled = true;
                                c.channels.read_text = true;
                                c.channels.since = (!existing).then(Timestamp::now);
                            });
                        }
                        if let Some(id) = created {
                            let mailbox = AppState::mailbox(cx);
                            mailbox.update(cx, |mailbox, cx| mailbox.reload_channels(cx));
                            crate::ui::thread_list::go_to_view(
                                &mailbox,
                                MailboxView::Channel(id),
                                cx,
                            );
                        }
                        cx.emit(DismissEvent);
                    }
                    Err(Error::Invalid(message)) => this.error = Some(message.into()),
                    Err(error) => this.error = Some(error.to_string().into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Title, explanation and the button that does it.
    fn wording(&self, cx: &App) -> (String, String, &'static str) {
        let model = rumomail_ai::models::sorter(&AppState::get(cx).config);
        let (model, company) = rumomail_ai::models::sorter_name(Some(&model));
        let title = self
            .channel
            .as_ref()
            .map(Channel::title)
            .unwrap_or_default();
        match self.purpose {
            Purpose::SetUp => (
                "Sort your Inbox into channels".into(),
                format!(
                    "Mail lands in channels like #newsletters and #receipts, and you can make your \
                 own. Your Inbox stays as it is, and nothing changes in your mail account.\n\n\
                 {model} does the sorting with your own AI account. {company} is sent the sender, subject and text of the mail it sorts. Very long messages are cut, \
                 and pictures, attachments and full link addresses are left out. Mail RumoMail \
                 recognises as carrying a one-time code is not sent."
                ),
                "Sort Mail",
            ),
            Purpose::New => (
                "New channel".into(),
                "Put a few conversations in it and similar mail will follow. A description helps \
                 from the first one."
                    .into(),
                "Create",
            ),
            Purpose::Edit(_) => (
                format!("Edit {title}"),
                match self.channel.as_ref().map_or("", |c| &c.learned) {
                    "" => "The description tells the sorter what belongs here. It also learns \
                           from the mail you move here."
                        .into(),
                    learned => format!(
                        "The description tells the sorter what belongs here.\n\n\
                         Learned from the mail you moved here: {learned}"
                    ),
                },
                "Save",
            ),
            Purpose::Delete(_) => (
                format!("Delete {title}?"),
                "Its mail stays in your Inbox and is sorted into the other channels. What you \
                 taught this channel is forgotten."
                    .into(),
                "Delete",
            ),
        }
    }
}

/// The mail to sort: what is chosen, its name and what it means.
const SCOPES: [(bool, &str, &str); 2] = [
    (
        false,
        "New mail only",
        "Mail already in your Inbox stays where it is.",
    ),
    (
        true,
        "Existing mail too",
        "Sorts your whole Inbox again, except what you moved yourself. A large Inbox takes a \
         while and uses more of your AI allowance.",
    ),
];

impl ChannelDialog {
    fn render_scopes(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap(space::S2)
            .children(SCOPES.map(|(existing, name, about)| {
                let active = self.existing == existing;
                div()
                    .a11y(
                        ("channel-scope", usize::from(existing)),
                        gpui::Role::RadioButton,
                        format!("{name}. {about}"),
                    )
                    .aria_toggled(if active {
                        gpui::Toggled::True
                    } else {
                        gpui::Toggled::False
                    })
                    .flex()
                    .gap(space::S2)
                    .p(space::S3)
                    .rounded(radius::LG)
                    .border_1()
                    .border_color(if active { theme.accent } else { theme.border })
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| this.choose(existing, cx)))
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .mt(px(2.))
                            .size(px(14.))
                            .rounded(radius::FULL)
                            .border_1()
                            .border_color(if active {
                                theme.accent
                            } else {
                                theme.text_faint
                            })
                            .when(active, |el| {
                                el.child(div().size(px(8.)).rounded(radius::FULL).bg(theme.accent))
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .child(div().text_color(theme.text).child(name))
                            .child(
                                div()
                                    .text_size(text::SM)
                                    .text_color(theme.text_muted)
                                    .child(about),
                            ),
                    )
            }))
    }
}

impl Render for ChannelDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let (title, explanation, verb) = self.wording(cx);
        let fields = matches!(self.purpose, Purpose::New | Purpose::Edit(_));
        let confirm = Button::new("channel-confirm", verb)
            .key(display_keys("enter"))
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, _, cx| this.confirm(cx)));
        div()
            .id("channel-dialog")
            .key_context(context::MODAL)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|_, _: &Cancel, _, cx| cx.emit(DismissEvent)))
            .on_action(cx.listener(|this, _: &Confirm, _, cx| this.confirm(cx)))
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.choose(true, cx)))
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.choose(false, cx)))
            .child(
                ModalFrame::new()
                    .title(title)
                    .width(px(460.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(space::S3)
                            .children(explanation.split("\n\n").enumerate().map(|(ix, part)| {
                                div()
                                    .text_color(theme.text_muted)
                                    .child(crate::ui::a11y::text(
                                        ("channel-explanation", ix),
                                        part.to_owned(),
                                    ))
                            }))
                            .when(self.purpose == Purpose::SetUp, |el| {
                                el.child(self.render_scopes(&theme, cx))
                            })
                            .when(fields, |el| {
                                el.child(TextField::new(&self.name).label("#"))
                                    .child(TextField::new(&self.about))
                            })
                            .when_some(self.error.clone(), |el, error| {
                                el.child(
                                    div()
                                        .text_size(text::SM)
                                        .text_color(theme.danger)
                                        .child(crate::ui::a11y::text("channel-error", error)),
                                )
                            }),
                    )
                    .footer(
                        div()
                            .flex()
                            .flex_1()
                            .items_center()
                            .justify_end()
                            .gap(space::S2)
                            .child(
                                Button::new("channel-cancel", "Cancel")
                                    .key(display_keys("escape"))
                                    .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                            )
                            .child(if matches!(self.purpose, Purpose::Delete(_)) {
                                confirm.danger()
                            } else {
                                confirm.primary()
                            }),
                    ),
            )
    }
}
