//! The virtualised thread list. Owner: thread-list agent.
//!
//! **Foundation state:** this runs on generated placeholder rows to prove the
//! GPUI plumbing (uniform_list virtualisation, focus, keyboard navigation,
//! background loading). The owner replaces `PlaceholderRow` with
//! `romail_core::ThreadSummary` pages read from the store; the structure
//! (entity + focus handle + scroll handle + actions + events) stays.
//!
//! Rendering cost is O(visible rows): `uniform_list` only asks for the rows
//! in view, and every row has the fixed height `Theme::row_height`.

use crate::keymap::{
    OpenSelected, PageDown, PageUp, SelectFirst, SelectLast, SelectNext, SelectPrev, context,
};
use crate::theme::Theme;
use gpui::{
    AnyElement, App, Context, EventEmitter, FocusHandle, Focusable, FontWeight, ScrollStrategy,
    SharedString, Task, UniformListScrollHandle, Window, div, prelude::*, uniform_list,
};
use std::sync::Arc;

/// Stand-in for a `ThreadSummary` until the store is wired up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaceholderRow {
    pub sender: SharedString,
    pub subject: SharedString,
    pub snippet: SharedString,
    pub date: SharedString,
    pub unread: bool,
}

/// Deterministic sample rows. Pure CPU work; called on the background
/// executor to demonstrate (and test) the off-UI-thread loading path.
pub fn generate_placeholder_rows(count: usize) -> Vec<PlaceholderRow> {
    const SENDERS: [&str; 8] = [
        "Ada Lovelace",
        "Grace Hopper",
        "Linus Torvalds",
        "Margaret Hamilton",
        "Dennis Ritchie",
        "Barbara Liskov",
        "Ken Thompson",
        "Radia Perlman",
    ];
    const SUBJECTS: [&str; 6] = [
        "Quarterly planning notes",
        "Re: Build is green again",
        "Invoice for November",
        "Lunch on Thursday?",
        "Design review: sync engine",
        "Fwd: Conference travel",
    ];
    (0..count)
        .map(|i| PlaceholderRow {
            sender: SENDERS[i % SENDERS.len()].into(),
            subject: format!("{} #{}", SUBJECTS[i % SUBJECTS.len()], i + 1).into(),
            snippet: "Placeholder row rendered by uniform_list; only visible rows are built."
                .into(),
            date: format!("{:02}:{:02}", (i / 60) % 24, i % 60).into(),
            unread: i % 3 == 0,
        })
        .collect()
}

/// Emitted to whoever owns the list (the shell).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ThreadListEvent {
    /// The cursor moved to this row.
    SelectionChanged(usize),
    /// `enter`/`o`/double-click on this row.
    Opened(usize),
}

pub struct ThreadListView {
    focus_handle: FocusHandle,
    scroll_handle: UniformListScrollHandle,
    rows: Arc<Vec<PlaceholderRow>>,
    selected: usize,
    loading: bool,
    _load: Task<()>,
}

impl EventEmitter<ThreadListEvent> for ThreadListView {}

impl Focusable for ThreadListView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ThreadListView {
    /// Number of placeholder rows; large enough that a non-virtualised list
    /// would be visibly slow.
    pub const PLACEHOLDER_ROWS: usize = 50_000;

    pub fn new(cx: &mut Context<Self>) -> Self {
        // The canonical async pattern (ARCHITECTURE.md, "Threading model"):
        // blocking/CPU work on the background executor, result applied on the
        // foreground through a weak handle to the view.
        let load = cx.spawn(async move |this, cx| {
            let rows = cx
                .background_spawn(async move {
                    Arc::new(generate_placeholder_rows(Self::PLACEHOLDER_ROWS))
                })
                .await;
            this.update(cx, |this, cx| {
                this.rows = rows;
                this.loading = false;
                cx.notify();
            })
            .ok();
        });
        Self {
            focus_handle: cx.focus_handle(),
            scroll_handle: UniformListScrollHandle::new(),
            rows: Arc::new(Vec::new()),
            selected: 0,
            loading: true,
            _load: load,
        }
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    pub fn selected_index(&self) -> usize {
        self.selected
    }

    pub fn selected_row(&self) -> Option<&PlaceholderRow> {
        self.rows.get(self.selected)
    }

    /// Move the cursor to `index` (clamped), keep it in view, tell the owner.
    pub fn select(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.rows.is_empty() {
            return;
        }
        let index = index.min(self.rows.len() - 1);
        if index != self.selected {
            self.selected = index;
            cx.emit(ThreadListEvent::SelectionChanged(index));
        }
        self.scroll_handle
            .scroll_to_item(index, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn rows_per_page(&self, window: &Window, cx: &App) -> usize {
        let row = Theme::get(cx).row_height;
        ((window.viewport_size().height / row).floor() as usize)
            .saturating_sub(2)
            .max(1)
    }

    fn select_next(&mut self, _: &SelectNext, _: &mut Window, cx: &mut Context<Self>) {
        self.select(self.selected.saturating_add(1), cx);
    }

    fn select_prev(&mut self, _: &SelectPrev, _: &mut Window, cx: &mut Context<Self>) {
        self.select(self.selected.saturating_sub(1), cx);
    }

    fn select_first(&mut self, _: &SelectFirst, _: &mut Window, cx: &mut Context<Self>) {
        self.select(0, cx);
    }

    fn select_last(&mut self, _: &SelectLast, _: &mut Window, cx: &mut Context<Self>) {
        self.select(usize::MAX, cx);
    }

    fn page_down(&mut self, _: &PageDown, window: &mut Window, cx: &mut Context<Self>) {
        let page = self.rows_per_page(window, cx);
        self.select(self.selected.saturating_add(page), cx);
    }

    fn page_up(&mut self, _: &PageUp, window: &mut Window, cx: &mut Context<Self>) {
        let page = self.rows_per_page(window, cx);
        self.select(self.selected.saturating_sub(page), cx);
    }

    fn open_selected(&mut self, _: &OpenSelected, _: &mut Window, cx: &mut Context<Self>) {
        if !self.rows.is_empty() {
            cx.emit(ThreadListEvent::Opened(self.selected));
        }
    }

    /// Returns `AnyElement` rather than `impl IntoElement`: in edition 2024 an
    /// `impl Trait` return type captures the `&self`/`cx` lifetimes, which
    /// makes the rows unusable inside the `uniform_list` closure.
    fn render_row(&self, ix: usize, focused: bool, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::get(cx);
        let row = &self.rows[ix];
        let selected = ix == self.selected;
        let selection = if focused {
            theme.selection
        } else {
            theme.selection_inactive
        };
        let weight = if row.unread {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::NORMAL
        };
        let primary = if row.unread {
            theme.text
        } else {
            theme.text_muted
        };
        div()
            .id(ix)
            .h(theme.row_height)
            .w_full()
            .px_3()
            .flex()
            .flex_col()
            .justify_center()
            .gap_0p5()
            .border_b_1()
            .border_color(theme.border)
            .when(selected, |el| el.bg(selection))
            .when(!selected, |el| {
                el.hover(|style| style.bg(theme.surface_hover))
            })
            .cursor_pointer()
            .on_click(cx.listener(move |this, _event, window, cx| {
                window.focus(&this.focus_handle, cx);
                this.select(ix, cx);
            }))
            .child(
                div()
                    .flex()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .font_weight(weight)
                            .text_color(primary)
                            .child(row.sender.clone()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(theme.text_faint)
                            .child(row.date.clone()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .text_sm()
                    .child(
                        div()
                            .flex_none()
                            .font_weight(weight)
                            .text_color(primary)
                            .child(row.subject.clone()),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(theme.text_faint)
                            .child(row.snippet.clone()),
                    ),
            )
            .into_any_element()
    }
}

impl Render for ThreadListView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let focused = self.focus_handle.is_focused(window);
        let body = if self.loading {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(theme.text_faint)
                .child("Loading…")
                .into_any_element()
        } else {
            uniform_list(
                "thread-rows",
                self.rows.len(),
                cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                    range
                        .map(|ix| this.render_row(ix, focused, cx))
                        .collect::<Vec<_>>()
                }),
            )
            .track_scroll(&self.scroll_handle)
            .flex_1()
            .into_any_element()
        };
        div()
            .id("thread-list")
            .key_context(format!("{} {}", context::MAIL_NAV, context::THREAD_LIST).as_str())
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_prev))
            .on_action(cx.listener(Self::select_first))
            .on_action(cx.listener(Self::select_last))
            .on_action(cx.listener(Self::page_down))
            .on_action(cx.listener(Self::page_up))
            .on_action(cx.listener(Self::open_selected))
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.surface)
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholder_rows_are_deterministic() {
        let a = generate_placeholder_rows(10);
        let b = generate_placeholder_rows(10);
        assert_eq!(a, b);
        assert_eq!(a.len(), 10);
        assert_eq!(a[0].subject.as_ref(), "Quarterly planning notes #1");
        assert!(a[0].unread);
        assert!(!a[1].unread);
        assert!(generate_placeholder_rows(0).is_empty());
    }
}
