//! The root view: titlebar, three panes, focus routing. Owner: shell agent.
//!
//! ```text
//! +----------------------------------------------------------------+
//! | titlebar (traffic lights, title, sync status)                   |
//! +-----------+----------------------+------------------------------+
//! | sidebar   | thread list          | reader                       |
//! | accounts  | (uniform_list)       | (conversation)               |
//! | + labels  |                      |                              |
//! +-----------+----------------------+------------------------------+
//! ```
//!
//! **Foundation state:** the sidebar and reader are placeholders rendered by
//! the shell itself; their owners replace them with real entities
//! (`ui::sidebar::Sidebar`, `ui::reader::Reader`). Overlays (composer,
//! palette, search, settings, AI panel, help) are added as siblings of the
//! pane row so they are never inside a `MailNav` key context.

use crate::keymap::{
    BackToList, Cancel, FocusNextPane, FocusPrevPane, SelectNext, SelectPrev, context,
};
use crate::theme::Theme;
use crate::ui::thread_list::{PlaceholderRow, ThreadListEvent, ThreadListView};
use gpui::{
    App, Context, Entity, FocusHandle, Focusable, FontWeight, SharedString, Subscription, Window,
    div, prelude::*,
};

/// The three panes, in tab order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Pane {
    Sidebar,
    ThreadList,
    Reader,
}

impl Pane {
    pub fn next(self) -> Pane {
        match self {
            Pane::Sidebar => Pane::ThreadList,
            Pane::ThreadList => Pane::Reader,
            Pane::Reader => Pane::Sidebar,
        }
    }
    pub fn prev(self) -> Pane {
        match self {
            Pane::Sidebar => Pane::Reader,
            Pane::ThreadList => Pane::Sidebar,
            Pane::Reader => Pane::ThreadList,
        }
    }
}

const PLACEHOLDER_MAILBOXES: [&str; 6] =
    ["Inbox", "Starred", "Sent", "Drafts", "All Mail", "Trash"];

pub struct Shell {
    focus_handle: FocusHandle,
    sidebar_focus: FocusHandle,
    reader_focus: FocusHandle,
    thread_list: Entity<ThreadListView>,
    sidebar_selected: usize,
    /// The row shown in the reader placeholder.
    opened: Option<PlaceholderRow>,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for Shell {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Shell {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let thread_list = cx.new(ThreadListView::new);
        let subscription = cx.subscribe(&thread_list, Self::on_thread_list_event);
        // Keyboard-first: the list has focus as soon as the window opens.
        let list_focus = thread_list.focus_handle(cx);
        window.focus(&list_focus, cx);
        Self {
            focus_handle: cx.focus_handle(),
            sidebar_focus: cx.focus_handle(),
            reader_focus: cx.focus_handle(),
            thread_list,
            sidebar_selected: 0,
            opened: None,
            _subscriptions: vec![subscription],
        }
    }

    pub fn thread_list(&self) -> &Entity<ThreadListView> {
        &self.thread_list
    }

    pub fn opened(&self) -> Option<&PlaceholderRow> {
        self.opened.as_ref()
    }

    pub fn sidebar_selected(&self) -> usize {
        self.sidebar_selected
    }

    /// Which pane currently contains keyboard focus, if any.
    pub fn focused_pane(&self, window: &Window, cx: &App) -> Option<Pane> {
        if self.sidebar_focus.contains_focused(window, cx) {
            Some(Pane::Sidebar)
        } else if self
            .thread_list
            .focus_handle(cx)
            .contains_focused(window, cx)
        {
            Some(Pane::ThreadList)
        } else if self.reader_focus.contains_focused(window, cx) {
            Some(Pane::Reader)
        } else {
            None
        }
    }

    pub fn focus_pane(&mut self, pane: Pane, window: &mut Window, cx: &mut Context<Self>) {
        let handle = match pane {
            Pane::Sidebar => self.sidebar_focus.clone(),
            Pane::ThreadList => self.thread_list.focus_handle(cx),
            Pane::Reader => self.reader_focus.clone(),
        };
        window.focus(&handle, cx);
        cx.notify();
    }

    fn on_thread_list_event(
        &mut self,
        list: Entity<ThreadListView>,
        event: &ThreadListEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            ThreadListEvent::SelectionChanged(_) | ThreadListEvent::Opened(_) => {
                self.opened = list.read(cx).selected_row().cloned();
                cx.notify();
            }
        }
    }

    fn focus_next_pane(&mut self, _: &FocusNextPane, window: &mut Window, cx: &mut Context<Self>) {
        let next = self
            .focused_pane(window, cx)
            .map_or(Pane::ThreadList, Pane::next);
        self.focus_pane(next, window, cx);
    }

    fn focus_prev_pane(&mut self, _: &FocusPrevPane, window: &mut Window, cx: &mut Context<Self>) {
        let prev = self
            .focused_pane(window, cx)
            .map_or(Pane::ThreadList, Pane::prev);
        self.focus_pane(prev, window, cx);
    }

    fn back_to_list(&mut self, _: &BackToList, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_pane(Pane::ThreadList, window, cx);
    }

    fn cancel(&mut self, _: &Cancel, window: &mut Window, cx: &mut Context<Self>) {
        // With no overlays yet, escape just returns to the list.
        self.focus_pane(Pane::ThreadList, window, cx);
    }

    fn sidebar_next(&mut self, _: &SelectNext, _: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_selected = (self.sidebar_selected + 1).min(PLACEHOLDER_MAILBOXES.len() - 1);
        cx.notify();
    }

    fn sidebar_prev(&mut self, _: &SelectPrev, _: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_selected = self.sidebar_selected.saturating_sub(1);
        cx.notify();
    }

    fn render_titlebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx);
        let count = self.thread_list.read(cx).len();
        let status: SharedString = if self.thread_list.read(cx).is_loading() {
            "Loading…".into()
        } else {
            format!("{count} placeholder threads").into()
        };
        div()
            .h(theme.titlebar_height)
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            // Leave room for the traffic lights.
            .pl(gpui::px(84.))
            .pr_3()
            .bg(theme.surface)
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .child("Romail"),
            )
            .child(div().text_xs().text_color(theme.text_faint).child(status))
    }

    fn render_sidebar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx);
        let focused = self.sidebar_focus.is_focused(window);
        let selection = if focused {
            theme.selection
        } else {
            theme.selection_inactive
        };
        div()
            .id("sidebar")
            .key_context(format!("{} {}", context::MAIL_NAV, context::SIDEBAR).as_str())
            .track_focus(&self.sidebar_focus)
            .on_action(cx.listener(Self::sidebar_next))
            .on_action(cx.listener(Self::sidebar_prev))
            .w(theme.sidebar_width)
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .gap_0p5()
            .p_2()
            .bg(theme.surface)
            .border_r_1()
            .border_color(if focused {
                theme.border_focused
            } else {
                theme.border
            })
            .child(
                div()
                    .px_2()
                    .py_1()
                    .text_xs()
                    .text_color(theme.text_faint)
                    .child("demo@romail.invalid"),
            )
            .children(PLACEHOLDER_MAILBOXES.iter().enumerate().map(|(ix, name)| {
                let selected = ix == self.sidebar_selected;
                div()
                    .id(("mailbox", ix))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .text_sm()
                    .text_color(if selected {
                        theme.text
                    } else {
                        theme.text_muted
                    })
                    .when(selected, |el| el.bg(selection))
                    .when(!selected, |el| {
                        el.hover(|style| style.bg(theme.surface_hover))
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _event, window, cx| {
                        this.sidebar_selected = ix;
                        this.focus_pane(Pane::Sidebar, window, cx);
                    }))
                    .child(*name)
            }))
    }

    fn render_reader(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx);
        let focused = self.reader_focus.is_focused(window);
        let content = match &self.opened {
            Some(row) => div()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .text_xl()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child(row.subject.clone()),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.text_muted)
                        .child(format!("{} · {}", row.sender, row.date)),
                )
                .child(
                    div()
                        .pt_2()
                        .text_sm()
                        .text_color(theme.text)
                        .child(row.snippet.clone()),
                ),
            None => div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_1()
                .text_sm()
                .text_color(theme.text_faint)
                .child("No conversation selected")
                .child("j / k to move · enter to open · tab to switch panes"),
        };
        div()
            .id("reader")
            .key_context(format!("{} {}", context::MAIL_NAV, context::READER).as_str())
            .track_focus(&self.reader_focus)
            .flex_1()
            .min_w_0()
            .h_full()
            .p_6()
            .bg(theme.background)
            .border_l_1()
            .border_color(if focused {
                theme.border_focused
            } else {
                theme.border
            })
            .child(content)
    }
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        div()
            .id("romail-shell")
            .key_context(context::ROOT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::focus_next_pane))
            .on_action(cx.listener(Self::focus_prev_pane))
            .on_action(cx.listener(Self::back_to_list))
            .on_action(cx.listener(Self::cancel))
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.background)
            .text_color(theme.text)
            .child(self.render_titlebar(cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(self.render_sidebar(window, cx))
                    .child(
                        div()
                            .w(theme.list_width)
                            .flex_none()
                            .h_full()
                            .child(self.thread_list.clone()),
                    )
                    .child(self.render_reader(window, cx)),
            )
    }
}
