//! The Canvas "Suggestions" section: what the heartbeat proposes, each with
//! a one-line reason, Accept and Dismiss; and what Romail now does by
//! itself ("Learned: labelling mail from X as Y"), with Undo and "Stop
//! doing this". Shown above today's briefing only; nothing when there is
//! nothing to say. Accept acts at once (no confirmation dialog); every
//! change it makes can be undone.

use super::LearnHub;
use crate::theme::{Theme, radius, space, text};
use crate::ui::components::{Button, Icon, IconName};
use gpui::{
    AnyElement, App, Entity, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, div, px,
};
use romail_core::learn::{Suggestion, SuggestionKind};

/// Suggestions shown at once; the rest wait in Settings › Learning.
pub const SHOWN: usize = 4;

fn icon(kind: SuggestionKind) -> IconName {
    match kind {
        SuggestionKind::Unsubscribe => IconName::Mail,
        SuggestionKind::AutoArchive => IconName::Archive,
        SuggestionKind::AutoLabel => IconName::Tag,
        SuggestionKind::SkipInbox => IconName::Inbox,
        SuggestionKind::Vip => IconName::Star,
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
    }
}

/// "Learned: labelling mail from X as Y".
pub fn learned(s: &Suggestion) -> String {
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

/// The section, or `None` when there is nothing to show.
pub fn render(hub: &Entity<LearnHub>, cx: &App) -> Option<AnyElement> {
    let state = hub.read(cx);
    let open = &state.snapshot.open;
    let automated = &state.snapshot.automated;
    if open.is_empty() && automated.is_empty() {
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
        for s in automated.iter().take(2) {
            let busy = state.is_pending(&s.id);
            let (undo_hub, stop_hub) = (hub.clone(), hub.clone());
            let (undo_id, stop_id) = (s.id.clone(), s.id.clone());
            rows.push(row(
                &theme,
                &format!("learn-auto-{}", s.id),
                IconName::Check,
                learned(s),
                format!("{} Romail does this by itself now.", sentence(&s.reason)),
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
            let (accept_hub, dismiss_hub) = (hub.clone(), hub.clone());
            let (accept_id, dismiss_id) = (s.id.clone(), s.id.clone());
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
                ],
            ));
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
                .child(
                    div()
                        .text_size(text::XS)
                        .text_color(theme.text_muted)
                        .truncate()
                        .child(reason),
                ),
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
