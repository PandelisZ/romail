//! The conversation reader. Owner: reader agent.
//!
//! **Baseline (shell):** shows [`Mailbox::open_thread`]: loads the thread and
//! renders every body to [`RenderedBody`] blocks on the background executor,
//! then draws subject, label chips, a toolbar and one card per message.
//! `j`/`k`/`space` scroll, `n`/`p` step through messages. Links open only
//! when clicked and only for `http`, `https` and `mailto`.
//!
//! Left for the owner: collapsing read messages, attachments (chips are
//! shown but `fetch_attachment` is not wired), the "remote images blocked"
//! notice, text selection and copy, inline reply, showing quoted text
//! collapsed, print.
//!
//! **Security:** this view never renders HTML or fetches anything. It draws
//! the sanitised block model that `MailService::render_body` returns; keep
//! it that way (`ARCHITECTURE.md` §6).
//!
//! Entry points: [`Reader::new`], [`Reader::thread`], [`render_body`].

use crate::format;
use crate::keymap::{
    AiSummarize, Archive, Forward, MarkUnread, NextMessage, PageDown, PageUp, PrevMessage, Reply,
    ReplyAll, SelectFirst, SelectLast, SelectNext, SelectPrev, ToggleStar, Trash, context,
    display_keys,
};
use crate::state::{AppState, Mailbox, MailboxEvent};
use crate::theme::{Theme, radius, space, text};
use crate::ui::components::scroll::scroll_by;
use crate::ui::components::{Avatar, Chip, Icon, IconButton, IconName, KeyHint, ScrollArea};
use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable, FontStyle, FontWeight,
    HighlightStyle, InteractiveText, ScrollHandle, SharedString, StrikethroughStyle, StyledText,
    Subscription, UnderlineStyle, Window, div, prelude::*, px,
};
use romail_core::service::MailService;
use romail_core::{BodyBlock, RenderedBody, TextSpan, ThreadDetail, ThreadKey};
use std::ops::Range;
use std::sync::Arc;

/// A thread ready to draw.
pub struct LoadedThread {
    pub detail: ThreadDetail,
    /// One per message, same order as `detail.messages`.
    pub bodies: Vec<RenderedBody>,
}

/// Link targets the reader is willing to hand to the system.
pub fn is_safe_link(url: &str) -> bool {
    let lower = url.trim_start().to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://") || lower.starts_with("mailto:")
}

pub struct Reader {
    focus_handle: FocusHandle,
    mailbox: Entity<Mailbox>,
    service: Arc<dyn MailService>,
    scroll: ScrollHandle,
    thread: Option<Arc<LoadedThread>>,
    loading: bool,
    generation: u64,
    /// The message `n`/`p` last moved to.
    message_cursor: usize,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for Reader {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Reader {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let mailbox = AppState::mailbox(cx);
        let subscription = cx.subscribe(&mailbox, Self::on_mailbox_event);
        let mut this = Self {
            focus_handle: cx.focus_handle(),
            service: AppState::service(cx),
            mailbox,
            scroll: ScrollHandle::new(),
            thread: None,
            loading: false,
            generation: 0,
            message_cursor: 0,
            _subscriptions: vec![subscription],
        };
        this.load(true, cx);
        this
    }

    /// The thread on screen, once loaded.
    pub fn thread(&self) -> Option<&LoadedThread> {
        self.thread.as_deref()
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    fn on_mailbox_event(
        &mut self,
        mailbox: Entity<Mailbox>,
        event: &MailboxEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            MailboxEvent::OpenThreadChanged => self.load(true, cx),
            MailboxEvent::ThreadsChanged(changes) => {
                let affected = mailbox.read(cx).open_thread().is_some_and(|open| {
                    open.account_id == changes.account_id
                        && changes.threads_changed.contains(&open.thread_id)
                });
                if affected {
                    self.load(false, cx);
                }
            }
            MailboxEvent::LabelsChanged(_) => cx.notify(),
            _ => {}
        }
    }

    /// Load the open thread. `reset` scrolls back to the top (a different
    /// thread); otherwise the current one is refreshed in place.
    fn load(&mut self, reset: bool, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        let Some(key) = self.mailbox.read(cx).open_thread().cloned() else {
            self.thread = None;
            self.loading = false;
            cx.notify();
            return;
        };
        if reset {
            self.message_cursor = 0;
            self.scroll.set_offset(gpui::point(px(0.), px(0.)));
        }
        self.loading = true;
        let service = self.service.clone();
        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_spawn(async move { load_thread(service.as_ref(), &key) })
                .await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.loading = false;
                match loaded {
                    Ok(thread) => this.thread = Some(Arc::new(thread)),
                    Err(error) => {
                        tracing::warn!(%error, "loading the thread failed");
                        this.thread = None;
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn scroll_lines(&mut self, lines: f32, cx: &mut Context<Self>) {
        scroll_by(&self.scroll, px(56. * lines));
        cx.notify();
    }

    fn scroll_pages(&mut self, pages: f32, cx: &mut Context<Self>) {
        let height = f32::from(self.scroll.bounds().size.height).max(200.);
        scroll_by(&self.scroll, px(height * 0.85 * pages));
        cx.notify();
    }

    fn select_next(&mut self, _: &SelectNext, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_lines(1., cx);
    }
    fn select_prev(&mut self, _: &SelectPrev, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_lines(-1., cx);
    }
    fn page_down(&mut self, _: &PageDown, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_pages(1., cx);
    }
    fn page_up(&mut self, _: &PageUp, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_pages(-1., cx);
    }
    fn select_first(&mut self, _: &SelectFirst, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll.set_offset(gpui::point(px(0.), px(0.)));
        cx.notify();
    }
    fn select_last(&mut self, _: &SelectLast, _: &mut Window, cx: &mut Context<Self>) {
        scroll_by(&self.scroll, px(1.0e7));
        cx.notify();
    }

    fn go_to_message(&mut self, index: usize, cx: &mut Context<Self>) {
        let count = self.thread.as_ref().map_or(0, |t| t.detail.messages.len());
        if count == 0 {
            return;
        }
        self.message_cursor = index.min(count - 1);
        // Child 0 of the scroll area is the header.
        self.scroll.scroll_to_item(self.message_cursor + 1);
        cx.notify();
    }
    fn next_message(&mut self, _: &NextMessage, _: &mut Window, cx: &mut Context<Self>) {
        self.go_to_message(self.message_cursor + 1, cx);
    }
    fn prev_message(&mut self, _: &PrevMessage, _: &mut Window, cx: &mut Context<Self>) {
        self.go_to_message(self.message_cursor.saturating_sub(1), cx);
    }

    fn render_toolbar(&self, starred: bool, cx: &App) -> impl IntoElement + use<> {
        let theme = Theme::get(cx);
        let key = |keys: &str| display_keys(keys);
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(space::S0_5)
            .child(
                IconButton::new("reader-archive", IconName::Archive)
                    .tooltip("Archive", Some(&key("e")))
                    .action(Box::new(Archive)),
            )
            .child(
                IconButton::new("reader-trash", IconName::Trash)
                    .tooltip("Move to Trash", Some(&key("#")))
                    .action(Box::new(Trash)),
            )
            .child(
                IconButton::new("reader-unread", IconName::Mail)
                    .tooltip("Mark unread", Some(&key("shift-u")))
                    .action(Box::new(MarkUnread)),
            )
            .child(
                IconButton::new(
                    "reader-star",
                    if starred {
                        IconName::StarFilled
                    } else {
                        IconName::Star
                    },
                )
                .color(if starred {
                    theme.star
                } else {
                    theme.text_muted
                })
                .tooltip(if starred { "Unstar" } else { "Star" }, Some(&key("s")))
                .action(Box::new(ToggleStar)),
            )
            .child(div().w(px(1.)).h(px(16.)).mx(space::S1).bg(theme.border))
            .child(
                IconButton::new("reader-reply", IconName::Reply)
                    .tooltip("Reply", Some(&key("r")))
                    .action(Box::new(Reply)),
            )
            .child(
                IconButton::new("reader-reply-all", IconName::ReplyAll)
                    .tooltip("Reply all", Some(&key("a")))
                    .action(Box::new(ReplyAll)),
            )
            .child(
                IconButton::new("reader-forward", IconName::Forward)
                    .tooltip("Forward", Some(&key("f")))
                    .action(Box::new(Forward)),
            )
            .child(div().w(px(1.)).h(px(16.)).mx(space::S1).bg(theme.border))
            .child(
                IconButton::new("reader-summarize", IconName::Sparkles)
                    .tooltip("Summarize with AI", Some(&key("cmd-shift-s")))
                    .action(Box::new(AiSummarize)),
            )
    }

    fn render_header(&self, thread: &LoadedThread, cx: &App) -> AnyElement {
        let theme = Theme::get(cx);
        let mailbox = self.mailbox.read(cx);
        let summary = &thread.detail.summary;
        let chips: Vec<Chip> = summary
            .label_ids
            .iter()
            .filter_map(|id| mailbox.label(summary.key.account_id, id.as_str()))
            .filter(|label| !label.is_system())
            .map(|label| {
                let chip = Chip::new(label.name.clone());
                match theme.label_color(label) {
                    Some(color) => chip.color(color),
                    None => chip,
                }
            })
            .collect();
        let subject: SharedString = if summary.subject.is_empty() {
            "(no subject)".into()
        } else {
            summary.subject.clone().into()
        };
        div()
            .flex()
            .flex_col()
            .flex_none()
            .gap(space::S2)
            .px(space::S6)
            .pt(space::S5)
            .pb(space::S3)
            .child(
                div()
                    .flex()
                    .items_start()
                    .justify_between()
                    .gap(space::S4)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(text::XL)
                            .line_height(px(26.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child(subject),
                    ),
            )
            .when(!chips.is_empty(), |el| {
                el.child(div().flex().flex_wrap().gap(space::S1).children(chips))
            })
            .into_any_element()
    }

    fn render_message(&self, thread: &LoadedThread, index: usize, cx: &App) -> AnyElement {
        let theme = Theme::get(cx);
        let entry = &thread.detail.messages[index];
        let message = &entry.message;
        let me = self
            .mailbox
            .read(cx)
            .account(message.account_id)
            .map(|a| a.email.clone());
        let recipients: Vec<String> = message
            .to
            .iter()
            .chain(&message.cc)
            .map(|address| {
                if me.as_deref().is_some_and(|me| address.same_mailbox(me)) {
                    "me".to_owned()
                } else {
                    address.short().to_owned()
                }
            })
            .collect();
        let attachments: Vec<AnyElement> = message
            .attachments
            .iter()
            .filter(|a| !a.inline)
            .map(|attachment| {
                div()
                    .flex()
                    .items_center()
                    .gap(space::S1_5)
                    .h(px(26.))
                    .px(space::S2)
                    .rounded(radius::MD)
                    .border_1()
                    .border_color(theme.border)
                    .text_size(text::SM)
                    .text_color(theme.text_muted)
                    .child(
                        Icon::new(IconName::Paperclip)
                            .size(px(12.))
                            .color(theme.text_faint),
                    )
                    .child(attachment.filename.clone())
                    .child(
                        div()
                            .text_color(theme.text_faint)
                            .child(format::file_size(attachment.size)),
                    )
                    .into_any_element()
            })
            .collect();
        div()
            .flex()
            .flex_col()
            .flex_none()
            .gap(space::S3)
            .mx(space::S4)
            .mb(space::S3)
            .p(space::S4)
            .rounded(radius::LG)
            .border_1()
            .border_color(theme.border)
            .bg(theme.surface)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(space::S3)
                    .child(Avatar::new(message.from.display().to_owned()).size(px(30.)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(1.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(space::S2)
                                    .child(
                                        div()
                                            .flex_none()
                                            .text_size(text::BASE)
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.text)
                                            .child(message.from.display().to_owned()),
                                    )
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_size(text::SM)
                                            .text_color(theme.text_faint)
                                            .child(message.from.email.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(text::SM)
                                    .text_color(theme.text_faint)
                                    .child(format!("to {}", recipients.join(", "))),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(text::SM)
                            .text_color(theme.text_faint)
                            .child(format::full_date(message.date)),
                    ),
            )
            .child(match thread.bodies.get(index) {
                Some(body) if !body.blocks.is_empty() => render_body(body, index, cx),
                _ => div()
                    .text_size(text::BODY)
                    .text_color(theme.text_faint)
                    .child(if entry.body.is_some() {
                        "(empty message)"
                    } else {
                        "This message has not been downloaded yet."
                    })
                    .into_any_element(),
            })
            .when(!attachments.is_empty(), |el| {
                el.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(space::S2)
                        .children(attachments),
                )
            })
            .into_any_element()
    }

    fn render_empty(&self, cx: &App) -> AnyElement {
        let theme = Theme::get(cx);
        let hint = |keys: &str, label: &'static str| {
            div()
                .flex()
                .items_center()
                .gap(space::S2)
                .child(KeyHint::keys(keys))
                .child(label)
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(space::S3)
            .text_size(text::BASE)
            .text_color(theme.text_faint)
            .child(
                Icon::new(IconName::MailOpen)
                    .size(px(28.))
                    .color(theme.text_faint),
            )
            .child(if self.loading {
                "Loading…"
            } else {
                "No conversation selected"
            })
            .child(
                div()
                    .flex()
                    .gap(space::S5)
                    .pt(space::S2)
                    .text_size(text::SM)
                    .child(hint("j", "next"))
                    .child(hint("k", "previous"))
                    .child(hint("enter", "open"))
                    .child(hint("cmd-k", "commands")),
            )
            .into_any_element()
    }
}

fn load_thread(service: &dyn MailService, key: &ThreadKey) -> romail_core::Result<LoadedThread> {
    let detail = service.load_thread(key)?;
    let bodies = detail
        .messages
        .iter()
        .map(|message| {
            message
                .body
                .as_ref()
                .map(|body| service.render_body(body))
                .unwrap_or_default()
        })
        .collect();
    Ok(LoadedThread { detail, bodies })
}

/// Spans flattened to one string, with style ranges and link ranges.
struct SpanLayout {
    content: String,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
    links: Vec<(Range<usize>, String)>,
}

fn layout_spans(spans: &[TextSpan], link_color: gpui::Hsla) -> SpanLayout {
    let mut text_out = String::new();
    let mut highlights = Vec::new();
    let mut links = Vec::new();
    for span in spans {
        let start = text_out.len();
        text_out.push_str(&span.text);
        let range = start..text_out.len();
        if range.is_empty() {
            continue;
        }
        let link = span.link.as_deref().filter(|url| is_safe_link(url));
        let styled = span.bold || span.italic || span.underline || span.strikethrough;
        if styled || link.is_some() {
            highlights.push((
                range.clone(),
                HighlightStyle {
                    color: link.map(|_| link_color),
                    font_weight: span.bold.then_some(FontWeight::SEMIBOLD),
                    font_style: span.italic.then_some(FontStyle::Italic),
                    underline: (span.underline || link.is_some()).then(|| UnderlineStyle {
                        thickness: px(1.),
                        ..Default::default()
                    }),
                    strikethrough: span.strikethrough.then(|| StrikethroughStyle {
                        thickness: px(1.),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ));
        }
        if let Some(url) = link {
            links.push((range, url.to_owned()));
        }
    }
    SpanLayout {
        content: text_out,
        highlights,
        links,
    }
}

fn render_spans(spans: &[TextSpan], id: (usize, usize), cx: &App) -> AnyElement {
    let theme = Theme::get(cx);
    let SpanLayout {
        content,
        highlights,
        links,
    } = layout_spans(spans, theme.accent);
    let styled = StyledText::new(content).with_highlights(highlights);
    if links.is_empty() {
        return styled.into_any_element();
    }
    let (ranges, urls): (Vec<_>, Vec<_>) = links.into_iter().unzip();
    InteractiveText::new(("body-text", id.0 * 100_000 + id.1), styled)
        .on_click(ranges, move |index, _window, cx| {
            // An explicit click on a link the sanitiser and `is_safe_link`
            // both accepted: hand it to the system browser / mail handler.
            if let Some(url) = urls.get(index).filter(|url| is_safe_link(url)) {
                cx.open_url(url);
            }
        })
        .into_any_element()
}

/// Draw a sanitised body. `message_index` only makes element ids unique.
pub fn render_body(body: &RenderedBody, message_index: usize, cx: &App) -> AnyElement {
    let theme = Theme::get(cx);
    let mut column = div()
        .flex()
        .flex_col()
        .gap(space::S2)
        .text_size(text::BODY)
        .line_height(px(21.))
        .text_color(theme.text);
    for (block_index, block) in body.blocks.iter().enumerate() {
        let id = (message_index, block_index);
        column = column.child(match block {
            BodyBlock::Paragraph { spans } => div().child(render_spans(spans, id, cx)),
            BodyBlock::Heading { level, spans } => div()
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(if *level <= 2 { text::LG } else { text::BODY })
                .child(render_spans(spans, id, cx)),
            BodyBlock::Quote { depth, spans } => div()
                .ml(space::S3 * f32::from(depth.saturating_sub(1).min(4)))
                .pl(space::S3)
                .border_l_2()
                .border_color(theme.border_strong)
                .text_color(theme.text_muted)
                .child(render_spans(spans, id, cx)),
            BodyBlock::ListItem {
                depth,
                ordinal,
                spans,
            } => div()
                .flex()
                .gap(space::S2)
                .ml(space::S4 * f32::from(depth.saturating_sub(1).min(4)))
                .child(
                    div()
                        .flex_none()
                        .w(px(16.))
                        .text_color(theme.text_faint)
                        .child(match ordinal {
                            Some(n) => format!("{n}."),
                            None => "•".to_owned(),
                        }),
                )
                .child(div().flex_1().min_w_0().child(render_spans(spans, id, cx))),
            BodyBlock::Preformatted { text: pre } => div()
                .p(space::S3)
                .rounded(radius::MD)
                .bg(theme.surface_hover)
                .font_family(theme.font_mono.clone())
                .text_size(text::SM)
                .child(pre.clone()),
            BodyBlock::Rule => div().h(px(1.)).my(space::S1).bg(theme.border),
            BodyBlock::ImagePlaceholder { alt } => div()
                .text_size(text::SM)
                .text_color(theme.text_faint)
                .child(if alt.is_empty() {
                    "[image not loaded]".to_owned()
                } else {
                    format!("[image not loaded: {alt}]")
                }),
        });
    }
    column.into_any_element()
}

impl Render for Reader {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let _ = window;
        let content = match self.thread.clone() {
            Some(thread) => {
                let mut area = ScrollArea::new("reader-scroll", &self.scroll)
                    .child(self.render_header(&thread, cx));
                for index in 0..thread.detail.messages.len() {
                    area = area.child(self.render_message(&thread, index, cx));
                }
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .h(px(36.))
                            .flex_none()
                            .flex()
                            .items_center()
                            .px(space::S3)
                            .border_b_1()
                            .border_color(theme.border)
                            .bg(theme.surface)
                            .child(self.render_toolbar(thread.detail.summary.starred, cx)),
                    )
                    .child(div().flex_1().min_h_0().child(area))
                    .into_any_element()
            }
            None => self.render_empty(cx),
        };
        div()
            .id("reader")
            .key_context(format!("{} {}", context::MAIL_NAV, context::READER).as_str())
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_prev))
            .on_action(cx.listener(Self::select_first))
            .on_action(cx.listener(Self::select_last))
            .on_action(cx.listener(Self::page_down))
            .on_action(cx.listener(Self::page_up))
            .on_action(cx.listener(Self::next_message))
            .on_action(cx.listener(Self::prev_message))
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.background)
            .child(content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_web_and_mail_links_are_safe() {
        assert!(is_safe_link("https://example.com/a?b=c"));
        assert!(is_safe_link("HTTP://example.com"));
        assert!(is_safe_link("mailto:someone@example.com"));
        for bad in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "data:text/html,<script>",
            "romail://x",
            "//example.com",
            "",
        ] {
            assert!(!is_safe_link(bad), "{bad}");
        }
    }

    #[test]
    fn spans_flatten_with_style_and_link_ranges() {
        let spans = vec![
            TextSpan::plain("See "),
            TextSpan {
                text: "the doc".into(),
                link: Some("https://example.com".into()),
                bold: true,
                ..Default::default()
            },
            TextSpan {
                text: " or this".into(),
                link: Some("javascript:alert(1)".into()),
                ..Default::default()
            },
        ];
        let SpanLayout {
            content,
            highlights,
            links,
        } = layout_spans(&spans, gpui::red());
        assert_eq!(content, "See the doc or this");
        assert_eq!(links, vec![(4..11, "https://example.com".to_owned())]);
        // The unsafe link is plain text: no highlight, no click target.
        assert_eq!(highlights.len(), 1);
        assert_eq!(highlights[0].0, 4..11);
        assert_eq!(highlights[0].1.font_weight, Some(FontWeight::SEMIBOLD));
        assert!(highlights[0].1.underline.is_some());
    }
}
