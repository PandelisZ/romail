//! The Canvas "Suggestions" section: what the heartbeat proposes, each with
//! a one-line reason, Accept, Dismiss and a quieter "Tell Romail" (a
//! one-line field for "what I want instead", `enter` sends, `escape`
//! closes); and what Romail now does by itself ("Learned: labelling mail
//! from X as Y") or because the user typed it ("Done: …"), with Undo and
//! "Stop doing this". Shown above today's briefing only; nothing when
//! there is nothing to say. Accept acts at once (no confirmation dialog);
//! every change it makes can be undone.

use super::{FeedbackNote, LearnHub};
use crate::keymap as km;
use crate::theme::{Theme, radius, space, text};
use crate::ui::components::{Button, Icon, IconButton, IconName};
use crate::ui::text_input::TextField;
use gpui::{
    AnyElement, App, Entity, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, div, prelude::FluentBuilder as _, px,
};
use romail_core::learn::{Suggestion, SuggestionKind, SuggestionOrigin};
use romail_learn::feedback::{self, Undo};

/// Suggestions shown at once; the rest wait in Settings › Learning.
pub const SHOWN: usize = 4;

fn icon(kind: SuggestionKind) -> IconName {
    match kind {
        SuggestionKind::Unsubscribe => IconName::Mail,
        SuggestionKind::AutoArchive => IconName::Archive,
        SuggestionKind::AutoLabel => IconName::Tag,
        SuggestionKind::SkipInbox => IconName::Inbox,
        SuggestionKind::Vip => IconName::Star,
        SuggestionKind::MarkRead => IconName::MailOpen,
    }
}

/// "Unsubscribe from news@letter.io", "Label mail from x as Bills", ...
/// A reason as a sentence (reasons are written without a full stop), so
/// another sentence can follow it.
pub fn sentence(reason: &str) -> String {
    let reason = reason.trim_end();
    if reason.ends_with(['.', '!', '?']) {
        reason.to_owned()
    } else {
        format!("{reason}.")
    }
}

pub fn title(s: &Suggestion) -> String {
    let who = if s.target.contains('@') {
        s.target.clone()
    } else {
        format!("anyone at {}", s.target)
    };
    match s.kind {
        SuggestionKind::Unsubscribe => format!("Unsubscribe from {who}"),
        SuggestionKind::AutoArchive => format!("Archive mail from {who} as it arrives"),
        SuggestionKind::AutoLabel => format!(
            "Label mail from {who} as {}",
            s.label_name.as_deref().unwrap_or("its label")
        ),
        SuggestionKind::SkipInbox => format!("Keep mail from {who} out of the Inbox"),
        SuggestionKind::Vip => format!("Make {who} a VIP"),
        SuggestionKind::MarkRead => format!("Mark mail from {who} as read"),
    }
}

/// "Learned: labelling mail from X as Y"; for what the user typed, "Done:
/// labelling mail from X as Y".
pub fn learned(s: &Suggestion) -> String {
    if s.origin == SuggestionOrigin::User {
        return feedback::done_line(s.kind, s, s.label_name.as_deref());
    }
    let who = if s.target.contains('@') {
        s.target.clone()
    } else {
        format!("anyone at {}", s.target)
    };
    format!(
        "Learned: labelling mail from {who} as {}",
        s.label_name.as_deref().unwrap_or("its label")
    )
}

/// The line under an announcement.
pub fn announcement_reason(s: &Suggestion) -> String {
    if s.origin == SuggestionOrigin::User {
        s.reason.clone()
    } else {
        format!("{} Romail does this by itself now.", sentence(&s.reason))
    }
}

/// The note shown as its own row (a revision is announced instead).
fn standalone(note: &FeedbackNote) -> bool {
    note.resolved && !matches!(note.undo, Some(Undo::Revision(_)))
}

/// The section, or `None` when there is nothing to show.
pub fn render(hub: &Entity<LearnHub>, cx: &App) -> Option<AnyElement> {
    let state = hub.read(cx);
    let open = &state.snapshot.open;
    let automated = &state.snapshot.automated;
    let note = state.note.as_ref();
    if open.is_empty() && automated.is_empty() && note.is_none() {
        return None;
    }
    let theme = Theme::get(cx).clone();
    let collapsed = state.collapsed;
    let count = open.len() + automated.len();

    let header = {
        let hub = hub.clone();
        div()
            .id("learn-band-header")
            .flex()
            .items_center()
            .gap(space::S2)
            .cursor_pointer()
            .on_click(move |_, _, cx| hub.update(cx, |h, cx| h.toggle_collapsed(cx)))
            .child(
                Icon::new(IconName::Sparkles)
                    .size(px(14.))
                    .color(theme.accent),
            )
            .child(
                div()
                    .text_size(text::SM)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .child("Suggestions"),
            )
            .child(
                div()
                    .text_size(text::XS)
                    .text_color(theme.text_faint)
                    .child(format!("from what you do · {count}")),
            )
            .child(div().flex_1())
            .child(
                Icon::new(if collapsed {
                    IconName::ChevronRight
                } else {
                    IconName::ChevronDown
                })
                .size(px(12.))
                .color(theme.text_faint),
            )
    };

    let mut rows: Vec<AnyElement> = Vec::new();
    if !collapsed {
        if let Some(note) = note.filter(|n| standalone(n)) {
            let (undo_hub, close_hub) = (hub.clone(), hub.clone());
            let mut buttons = Vec::new();
            if note.undo.is_some() {
                buttons.push(
                    Button::new("learn-note-undo", "Undo")
                        .small()
                        .on_click(move |_, _, cx| undo_hub.update(cx, |h, cx| h.undo_note(cx)))
                        .into_any_element(),
                );
            }
            buttons.push(
                IconButton::new("learn-note-close", IconName::Close)
                    .small()
                    .tooltip("Close", None)
                    .on_click(move |_, _, cx| close_hub.update(cx, |h, cx| h.clear_note(cx)))
                    .into_any_element(),
            );
            rows.push(row(
                &theme,
                "learn-note",
                IconName::Check,
                note.line.clone(),
                String::new(),
                buttons,
            ));
        }
        for s in automated.iter().take(2) {
            let busy = state.is_pending(&s.id);
            let (undo_hub, stop_hub) = (hub.clone(), hub.clone());
            let (undo_id, stop_id) = (s.id.clone(), s.id.clone());
            rows.push(row(
                &theme,
                &format!("learn-auto-{}", s.id),
                IconName::Check,
                learned(s),
                announcement_reason(s),
                vec![
                    Button::new(format!("learn-undo-{}", s.id), "Undo")
                        .small()
                        .disabled(busy)
                        .on_click(move |_, _, cx| {
                            undo_hub.update(cx, |h, cx| h.undo(&undo_id, cx));
                        })
                        .into_any_element(),
                    Button::new(format!("learn-stop-{}", s.id), "Stop doing this")
                        .small()
                        .ghost()
                        .disabled(busy)
                        .on_click(move |_, _, cx| {
                            stop_hub.update(cx, |h, cx| h.stop(&stop_id, cx));
                        })
                        .into_any_element(),
                ],
            ));
        }
        for s in open.iter().take(SHOWN) {
            let busy = state.is_pending(&s.id);
            let (accept_hub, dismiss_hub, tell_hub) = (hub.clone(), hub.clone(), hub.clone());
            let (accept_id, dismiss_id, tell_id) = (s.id.clone(), s.id.clone(), s.id.clone());
            let replying = state.reply_for() == Some(s.id.as_str());
            rows.push(row(
                &theme,
                &format!("learn-open-{}", s.id),
                icon(s.kind),
                title(s),
                s.reason.clone(),
                vec![
                    Button::new(format!("learn-accept-{}", s.id), "Accept")
                        .small()
                        .primary()
                        .disabled(busy)
                        .on_click(move |_, _, cx| {
                            let source = super::source(cx);
                            accept_hub.update(cx, |h, cx| h.accept(&accept_id, source, cx));
                        })
                        .into_any_element(),
                    Button::new(format!("learn-dismiss-{}", s.id), "Dismiss")
                        .small()
                        .ghost()
                        .disabled(busy)
                        .on_click(move |_, _, cx| {
                            dismiss_hub.update(cx, |h, cx| h.dismiss(&dismiss_id, cx));
                        })
                        .into_any_element(),
                    IconButton::new(format!("learn-tell-{}", s.id), IconName::Compose)
                        .small()
                        .selected(replying)
                        .disabled(busy)
                        .tooltip("Tell Romail what you want instead", None)
                        .on_click(move |_, window, cx| {
                            tell_hub.update(cx, |h, cx| h.open_reply(&tell_id, window, cx));
                        })
                        .into_any_element(),
                ],
            ));
            if let Some(reply) = state.reply.as_ref().filter(|r| r.id == s.id) {
                rows.push(reply_field(hub, &theme, reply, state.is_thinking(&s.id)));
            } else if let Some(note) = note.filter(|n| n.id == s.id && !n.resolved) {
                rows.push(note_line(&theme, note));
            }
        }
        if open.len() > SHOWN {
            rows.push(
                div()
                    .pt(space::S1)
                    .text_size(text::XS)
                    .text_color(theme.text_faint)
                    .child(format!(
                        "{} more in Settings › Learning",
                        open.len() - SHOWN
                    ))
                    .into_any_element(),
            );
        }
    }

    Some(
        div()
            .id("learn-band")
            .flex_none()
            .w_full()
            .max_w(px(crate::ui::canvas::COLUMN_WIDTH))
            .mx_auto()
            .px(px(crate::ui::canvas::GUTTER))
            .pt(space::S3)
            .child(
                div()
                    .w_full()
                    .px(space::S3)
                    .py(space::S2)
                    .rounded(radius::PANEL)
                    .bg(theme.surface_raised)
                    .border_1()
                    .border_color(theme.border_subtle)
                    .flex()
                    .flex_col()
                    .gap(space::S2)
                    .child(header)
                    .children(rows),
            )
            .into_any_element(),
    )
}

fn row(
    theme: &Theme,
    id: &str,
    icon: IconName,
    title: String,
    reason: String,
    buttons: Vec<AnyElement>,
) -> AnyElement {
    div()
        .id(gpui::SharedString::from(id.to_owned()))
        .flex()
        .items_center()
        .gap(space::S3)
        .pt(space::S2)
        .border_t_1()
        .border_color(theme.border_subtle)
        .child(
            div()
                .flex_none()
                .size(px(26.))
                .rounded_full()
                .bg(theme.accent_subtle)
                .flex()
                .items_center()
                .justify_center()
                .child(Icon::new(icon).size(px(13.)).color(theme.accent_text)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .text_size(text::SM)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .truncate()
                        .child(title),
                )
                .when(!reason.is_empty(), |el| {
                    el.child(
                        div()
                            .text_size(text::XS)
                            .text_color(theme.text_muted)
                            .truncate()
                            .child(reason),
                    )
                }),
        )
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(space::S1)
                .children(buttons),
        )
        .into_any_element()
}

/// Where the field and the notes start: under the row's text.
const TEXT_INSET: f32 = 26. + 12.;

/// The "Tell Romail" field under a suggestion.
fn reply_field(
    hub: &Entity<LearnHub>,
    theme: &Theme,
    reply: &super::Reply,
    thinking: bool,
) -> AnyElement {
    let cancel_hub = hub.clone();
    let hint = if thinking {
        "Thinking…"
    } else {
        "↩ send · esc cancel"
    };
    div()
        .id("learn-reply")
        .debug_selector(|| "learn-reply".into())
        .pl(px(TEXT_INSET))
        .pb(space::S1)
        .on_action(move |_: &km::Cancel, window, cx| {
            cancel_hub.update(cx, |h, cx| h.close_reply(window, cx));
        })
        .child(
            TextField::new(&reply.input).trailing(
                div()
                    .text_size(text::XS)
                    .text_color(theme.text_faint)
                    .child(hint),
            ),
        )
        .into_any_element()
}

/// What Romail made of the words, under a suggestion that stays.
fn note_line(theme: &Theme, note: &FeedbackNote) -> AnyElement {
    div()
        .id("learn-note-line")
        .debug_selector(|| "learn-note-line".into())
        .pl(px(TEXT_INSET))
        .pb(space::S1)
        .flex()
        .items_center()
        .gap(space::S1)
        .text_size(text::XS)
        .text_color(theme.text_muted)
        .child(
            Icon::new(IconName::Info)
                .size(px(12.))
                .color(theme.text_faint),
        )
        .child(div().min_w_0().truncate().child(note.line.clone()))
        .into_any_element()
}
