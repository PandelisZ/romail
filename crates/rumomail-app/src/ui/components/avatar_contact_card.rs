//! A18: the contact header card shown above a person's mail
//! (`MailboxView::Contact`). The list owner mounts it in the list header
//! and wires the actions; this component only draws:
//!
//! * the real avatar at the contact slot (initials fallback),
//! * the name and every merged address,
//! * sent / received counts and the last exchange,
//! * actions, one row that never wraps: Compose ⌘N and Copy address as
//!   labelled buttons, Search all mail / VIP / Block as icon buttons with
//!   tooltips; equal heights (22 pt), one centre line (UI_GUIDE section 0).
//!   Only the actions the owner wires are shown.
//! * a VIP person carries the [`VipMarker`] after the name (the reader
//!   header uses the same marker);
//! * a blocked person shows "Blocked" under the name and an Unblock
//!   button in place of the Block icon.
//! * **CRM**: what the user noted (company · title, tags as badges, the
//!   start of the notes) under the name, or an empty-state line inviting
//!   them to add details; **Edit Details…** opens the contact sheet
//!   (`ui::contact_sheet`) and a footnote says what the counts leave out.

use crate::theme::{Theme, radius, space, text};
use crate::ui::a11y::Accessible as _;
use crate::ui::components::{Avatar, Badge, BadgeTone, Button, Icon, IconButton, IconName};
use gpui::{
    App, ClickEvent, ElementId, FontWeight, IntoElement, RenderOnce, SharedString, Window, div,
    prelude::*, px,
};
use rumomail_avatars::AvatarSlot;

type Handler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// The header card for one person.
#[derive(IntoElement)]
pub struct ContactCard {
    name: SharedString,
    addresses: Vec<SharedString>,
    sent: u64,
    received: u64,
    last_exchange: Option<SharedString>,
    vip: bool,
    blocked: bool,
    on_compose: Option<Handler>,
    on_search: Option<Handler>,
    on_vip: Option<Handler>,
    on_block: Option<Handler>,
    on_unblock: Option<Handler>,
    on_copy: Option<Handler>,
    on_edit: Option<Handler>,
    /// "Title, Company".
    role: Option<SharedString>,
    tags: Vec<SharedString>,
    /// The start of the notes.
    note: Option<SharedString>,
    /// The person has no CRM record: say what could be added.
    no_details: bool,
    /// Lines describing the correspondence; replace [`Self::summary`].
    lines: Vec<SharedString>,
    footnote: Option<SharedString>,
}

impl ContactCard {
    /// `addresses[0]` is the primary address (the avatar's).
    pub fn new(name: impl Into<SharedString>, addresses: Vec<SharedString>) -> Self {
        Self {
            name: name.into(),
            addresses,
            sent: 0,
            received: 0,
            last_exchange: None,
            vip: false,
            blocked: false,
            on_compose: None,
            on_search: None,
            on_vip: None,
            on_block: None,
            on_unblock: None,
            on_copy: None,
            on_edit: None,
            role: None,
            tags: Vec::new(),
            note: None,
            no_details: false,
            lines: Vec::new(),
            footnote: None,
        }
    }
    /// "Title, Company" as the user noted it.
    pub fn role(mut self, role: impl Into<SharedString>) -> Self {
        let role = role.into();
        self.role = (!role.trim().is_empty()).then_some(role);
        self
    }
    pub fn tags(mut self, tags: Vec<SharedString>) -> Self {
        self.tags = tags;
        self
    }
    /// The notes (the card shows their first lines).
    pub fn note(mut self, notes: &str) -> Self {
        let excerpt: String = notes
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
        let excerpt = if excerpt.chars().count() > 160 {
            format!("{}…", excerpt.chars().take(159).collect::<String>())
        } else {
            excerpt
        };
        self.note = (!excerpt.is_empty()).then(|| excerpt.into());
        self
    }
    /// Nothing noted yet: show the empty-state line.
    pub fn no_details(mut self, none: bool) -> Self {
        self.no_details = none;
        self
    }
    /// Lines describing the correspondence (shown instead of the counts
    /// line when given).
    pub fn lines(mut self, lines: Vec<String>) -> Self {
        self.lines = lines.into_iter().map(SharedString::from).collect();
        self
    }
    pub fn footnote(mut self, text: impl Into<SharedString>) -> Self {
        self.footnote = Some(text.into());
        self
    }
    /// "Edit Details…": open the contact sheet.
    pub fn on_edit(mut self, f: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.on_edit = Some(Box::new(f));
        self
    }
    pub fn counts(mut self, sent: u64, received: u64) -> Self {
        self.sent = sent;
        self.received = received;
        self
    }
    /// e.g. "Last mail 3 Dec".
    pub fn last_exchange(mut self, text: impl Into<SharedString>) -> Self {
        self.last_exchange = Some(text.into());
        self
    }
    pub fn vip(mut self, vip: bool) -> Self {
        self.vip = vip;
        self
    }
    /// The person is blocked (in at least one account): "Blocked" shows
    /// under the name and Unblock replaces Block.
    pub fn blocked(mut self, blocked: bool) -> Self {
        self.blocked = blocked;
        self
    }
    pub fn on_compose(mut self, f: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.on_compose = Some(Box::new(f));
        self
    }
    pub fn on_search(mut self, f: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.on_search = Some(Box::new(f));
        self
    }
    pub fn on_vip(mut self, f: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.on_vip = Some(Box::new(f));
        self
    }
    pub fn on_block(mut self, f: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.on_block = Some(Box::new(f));
        self
    }
    pub fn on_unblock(mut self, f: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.on_unblock = Some(Box::new(f));
        self
    }
    pub fn on_copy(mut self, f: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.on_copy = Some(Box::new(f));
        self
    }

    /// The counts line, e.g. "12 sent · 30 received · Last mail 3 Dec".
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.sent > 0 {
            parts.push(format!("{} sent", self.sent));
        }
        if self.received > 0 {
            parts.push(format!("{} received", self.received));
        }
        if let Some(last) = &self.last_exchange {
            parts.push(last.to_string());
        }
        parts.join(" · ")
    }
}

/// The small "VIP" pill shown after a VIP's name: on the contact card and
/// in the reader's message header (A18).
#[derive(IntoElement)]
pub struct VipMarker {
    id: ElementId,
    selector: &'static str,
}

impl VipMarker {
    /// `selector` names it for window tests (`debug_bounds`).
    pub fn new(id: impl Into<ElementId>, selector: &'static str) -> Self {
        Self {
            id: id.into(),
            selector,
        }
    }
}

impl RenderOnce for VipMarker {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = Theme::get(cx);
        let selector = self.selector;
        div()
            .a11y_text(self.id, "VIP")
            .debug_selector(move || selector.to_owned())
            .flex()
            .flex_none()
            .items_center()
            .gap(px(2.))
            .h(px(16.))
            .px(px(5.))
            .rounded(radius::FULL)
            .bg(theme.star.opacity(0.16))
            .text_color(theme.star)
            .text_size(text::XS)
            .font_weight(FontWeight::SEMIBOLD)
            .child(
                Icon::new(IconName::StarFilled)
                    .size(px(9.))
                    .color(theme.star),
            )
            .child("VIP")
    }
}

fn button(label: &'static str, icon: IconName, handler: Handler) -> Button {
    Button::new(SharedString::from(format!("contact-card-{label}")), label)
        .small()
        .icon(icon)
        .on_click(handler)
}

/// A secondary action: an icon with a tooltip, so the row never wraps in
/// a narrow list (the card sits in the thread list's header).
fn icon_button(
    id: &'static str,
    icon: IconName,
    tooltip: &'static str,
    handler: Handler,
) -> IconButton {
    IconButton::new(SharedString::from(format!("contact-card-{id}")), icon)
        .small()
        .tooltip(tooltip, None)
        .on_click(handler)
}

impl RenderOnce for ContactCard {
    fn render(mut self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = Theme::get(cx);
        let summary = self.summary();
        let primary = self.addresses.first().cloned().unwrap_or_default();
        let others: Vec<SharedString> = self.addresses.iter().skip(1).cloned().collect();
        // Only actions the list owner wired are shown (no dead buttons).
        let compose = self
            .on_compose
            .take()
            .map(|h| button("Compose", IconName::Compose, h).key("⌘N").primary());
        let copy = self
            .on_copy
            .take()
            .map(|h| icon_button("copy", IconName::Copy, "Copy address", h));
        let edit = self.on_edit.take().map(|h| {
            IconButton::new("contact-card-edit", IconName::User)
                .small()
                .tooltip(
                    "Edit details: notes, company, tags and other addresses",
                    Some("cmd-shift-i"),
                )
                .on_click(h)
        });
        let search = self
            .on_search
            .take()
            .map(|h| icon_button("search", IconName::Search, "Search all mail", h));
        let vip = self.on_vip.take().map(|h| {
            let (icon, tip) = if self.vip {
                (
                    IconName::StarFilled,
                    "VIP: notified of new mail (click to stop)",
                )
            } else {
                (IconName::Bell, "Make VIP: notify me of new mail")
            };
            icon_button("vip", icon, tip, h).selected(self.vip)
        });
        let block = if self.blocked {
            self.on_unblock.take().map(|h| {
                Button::new("contact-card-unblock", "Unblock")
                    .small()
                    .icon(IconName::Spam)
                    .tooltip("Unblock: new mail from this address arrives again", None)
                    .on_click(h)
                    .into_any_element()
            })
        } else {
            self.on_block.take().map(|h| {
                icon_button(
                    "block",
                    IconName::Spam,
                    "Block sender: their Inbox mail and new mail go to Trash",
                    h,
                )
                .color(theme.danger)
                .into_any_element()
            })
        };
        let any_action = compose.is_some()
            || copy.is_some()
            || edit.is_some()
            || search.is_some()
            || vip.is_some()
            || block.is_some();
        let blocked_badge = self.blocked.then(|| {
            div()
                .id("contact-card-blocked")
                .pt(px(2.))
                .child(Badge::new("Blocked").tone(BadgeTone::Danger))
        });
        let vip_marker = self
            .vip
            .then(|| VipMarker::new("contact-card-vip-marker", "contact-card-vip-marker"));
        div()
            .id("contact-card")
            .flex()
            .flex_col()
            .gap(space::S3)
            .p(space::S4)
            .rounded(radius::LG)
            .bg(theme.surface_raised)
            .border_1()
            .border_color(theme.border_subtle)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(space::S4)
                    .child(
                        Avatar::new(self.name.clone())
                            .email(primary.clone())
                            .size(px(AvatarSlot::Contact.points() as f32))
                            .slot(AvatarSlot::Contact),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(space::S2)
                                    .min_w_0()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_size(text::XL)
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.text)
                                            .child(self.name.clone()),
                                    )
                                    .children(vip_marker),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(text::BASE)
                                    .text_color(theme.text_muted)
                                    .child(primary),
                            )
                            .children(others.into_iter().map(|address| {
                                div()
                                    .truncate()
                                    .text_size(text::SM)
                                    .text_color(theme.text_faint)
                                    .child(address)
                            }))
                            .when_some(self.role.clone(), |d, role| {
                                d.child(
                                    div()
                                        .id("contact-card-role")
                                        .truncate()
                                        .text_size(text::SM)
                                        .text_color(theme.text)
                                        .child(role),
                                )
                            })
                            .when(!self.tags.is_empty(), |d| {
                                d.child(
                                    div()
                                        .id("contact-card-tags")
                                        .flex()
                                        .flex_wrap()
                                        .gap(space::S1)
                                        .pt(px(2.))
                                        .children(self.tags.iter().cloned().map(Badge::new)),
                                )
                            })
                            .when_some(self.note.clone(), |d, note| {
                                d.child(
                                    div()
                                        .id("contact-card-note")
                                        .pt(px(2.))
                                        .text_size(text::SM)
                                        .text_color(theme.text_muted)
                                        .line_clamp(2)
                                        .child(note),
                                )
                            })
                            .when(self.no_details, |d| {
                                d.child(
                                    div()
                                        .id("contact-card-empty")
                                        .pt(px(2.))
                                        .text_size(text::SM)
                                        .text_color(theme.text_faint)
                                        .child("No details yet: add a company, tags or a note"),
                                )
                            })
                            .map(|d| {
                                if self.lines.is_empty() {
                                    d.when(!summary.is_empty(), |d| {
                                        d.child(
                                            div()
                                                .pt(px(2.))
                                                .text_size(text::SM)
                                                .text_color(theme.text_muted)
                                                .child(summary),
                                        )
                                    })
                                } else {
                                    d.children(self.lines.iter().cloned().enumerate().map(
                                        |(ix, line)| {
                                            div()
                                                .id(("contact-card-line", ix))
                                                .when(ix == 0, |el| el.pt(px(2.)))
                                                .text_size(text::SM)
                                                .text_color(theme.text_muted)
                                                .child(line)
                                        },
                                    ))
                                }
                            })
                            .children(blocked_badge),
                    ),
            )
            .when(any_action, |card| {
                card.child(
                    // Wraps rather than clipping: in a narrow list the
                    // icon group drops to a second line instead of losing
                    // VIP and Block off the card's edge.
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(space::S2)
                        .child(div().flex().items_center().gap(space::S2).children(compose))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(space::S1)
                                .children(edit)
                                .children(copy)
                                .children(search)
                                .children(vip)
                                .children(block),
                        ),
                )
            })
            .when_some(self.footnote, |card, footnote| {
                card.child(
                    div()
                        .text_size(text::XS)
                        .text_color(theme.text_faint)
                        .child(footnote),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_line() {
        let card = ContactCard::new("Ada", vec!["ada@x.example".into()])
            .counts(3, 12)
            .last_exchange("Last mail 3 Dec");
        assert_eq!(card.summary(), "3 sent · 12 received · Last mail 3 Dec");
        assert_eq!(ContactCard::new("Ada", vec![]).summary(), "");
    }
}
