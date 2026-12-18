//! The virtualised thread list. Owner: thread-list agent.
//!
//! **Baseline (shell):** store-backed and complete enough to use: it shows
//! [`Mailbox::query`], pages rows in from `MailStore::list_threads` on the
//! background executor, keeps the cursor and selection in the [`Mailbox`],
//! previews the cursor thread in the reader and refreshes when the service
//! reports `ThreadsChanged`. Left for the owner: label chips and richer row
//! content, shift-range selection, "select all" beyond the loaded pages,
//! drag and drop, per-row hover actions, remembering the cursor per mailbox.
//!
//! ## How it stays fast
//!
//! * `uniform_list` builds only the visible rows; every row is exactly
//!   `Theme::row_height` tall.
//! * The item count comes from `count_threads`; rows are fetched in pages of
//!   [`PAGE_SIZE`] by offset the first time a row of that page is rendered,
//!   so jumping to the end of a 50,000-thread mailbox loads one page.
//! * After a change, loaded pages are kept on screen (marked stale) until
//!   their replacement arrives: no flicker, no blocking.
//! * Results carry a generation number; anything that arrives for an older
//!   query is dropped.

use crate::format;
use crate::keymap::{
    OpenSelected, PageDown, PageUp, SelectAll, SelectFirst, SelectLast, SelectNext, SelectPrev,
    ToggleSelect, context,
};
use crate::state::{AppState, Mailbox, MailboxEvent};
use crate::theme::{Theme, space, text};
use crate::ui::components::{Icon, IconName};
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight,
    ScrollStrategy, Subscription, UniformListScrollHandle, Window, div, prelude::*, px,
    uniform_list,
};
use romail_core::query::{PageRequest, ThreadQuery};
use romail_core::store::MailStore;
use romail_core::{ThreadKey, ThreadSummary, Timestamp};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

/// Rows fetched per store read.
pub const PAGE_SIZE: usize = 100;

/// Emitted to whoever owns the list (the shell).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ThreadListEvent {
    /// The cursor moved to this row.
    CursorMoved(usize),
    /// `enter` / `o` / double-click: read this thread.
    Opened(ThreadKey),
}

pub struct ThreadList {
    focus_handle: FocusHandle,
    scroll_handle: UniformListScrollHandle,
    mailbox: Entity<Mailbox>,
    store: Arc<dyn MailStore>,
    query: ThreadQuery,
    /// Bumped whenever results of earlier reads must be ignored.
    generation: u64,
    total: usize,
    pages: HashMap<usize, Arc<Vec<ThreadSummary>>>,
    /// Loaded pages that predate the last change.
    stale: HashSet<usize>,
    in_flight: HashSet<usize>,
    selected: usize,
    /// True until the first count for the current query has arrived.
    loading: bool,
    now: Timestamp,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ThreadListEvent> for ThreadList {}

impl Focusable for ThreadList {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ThreadList {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let mailbox = AppState::mailbox(cx);
        let subscriptions = vec![
            cx.subscribe(&mailbox, Self::on_mailbox_event),
            cx.observe(&mailbox, |_, _, cx| cx.notify()),
        ];
        let mut this = Self {
            focus_handle: cx.focus_handle(),
            scroll_handle: UniformListScrollHandle::new(),
            store: AppState::store(cx),
            query: mailbox.read(cx).query().clone(),
            mailbox,
            generation: 0,
            total: 0,
            pages: HashMap::new(),
            stale: HashSet::new(),
            in_flight: HashSet::new(),
            selected: 0,
            loading: true,
            now: Timestamp::now(),
            _subscriptions: subscriptions,
        };
        this.reload(cx);
        this
    }

    // ---- model ----

    /// Number of threads in the current view (0 while the first count loads).
    pub fn len(&self) -> usize {
        self.total
    }

    pub fn is_empty(&self) -> bool {
        self.total == 0
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    pub fn selected_index(&self) -> usize {
        self.selected
    }

    /// The row at `index`, if its page has been loaded.
    pub fn row(&self, index: usize) -> Option<&ThreadSummary> {
        self.pages
            .get(&(index / PAGE_SIZE))
            .and_then(|page| page.get(index % PAGE_SIZE))
    }

    pub fn selected_thread(&self) -> Option<&ThreadSummary> {
        self.row(self.selected)
    }

    /// How many pages are in memory (tests assert paging stays lazy).
    pub fn loaded_pages(&self) -> usize {
        self.pages.len()
    }

    // ---- loading ----

    /// The query changed: forget everything and start at the top.
    fn reload(&mut self, cx: &mut Context<Self>) {
        self.query = self.mailbox.read(cx).query().clone();
        self.generation += 1;
        self.pages.clear();
        self.stale.clear();
        self.in_flight.clear();
        self.total = 0;
        self.selected = 0;
        self.loading = true;
        self.now = Timestamp::now();
        self.scroll_handle
            .scroll_to_item(0, ScrollStrategy::Nearest);
        self.load_count(cx);
        self.request_page(0, cx);
        cx.notify();
    }

    /// The data changed: keep showing what we have, refetch behind it.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        self.in_flight.clear();
        self.stale = self.pages.keys().copied().collect();
        self.now = Timestamp::now();
        self.load_count(cx);
        self.request_page(self.selected / PAGE_SIZE, cx);
        cx.notify();
    }

    fn load_count(&mut self, cx: &mut Context<Self>) {
        let (store, query, generation) = (self.store.clone(), self.query.clone(), self.generation);
        cx.spawn(async move |this, cx| {
            let count = cx
                .background_spawn(async move { store.count_threads(&query) })
                .await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                match count {
                    Ok(count) => {
                        this.total = count as usize;
                        // Pages past the new end no longer exist.
                        let total = this.total;
                        let last_page = total.saturating_sub(1) / PAGE_SIZE;
                        this.pages.retain(|page, _| total > 0 && *page <= last_page);
                        this.selected = this.selected.min(this.total.saturating_sub(1));
                    }
                    Err(error) => tracing::error!(%error, "counting threads failed"),
                }
                this.loading = false;
                this.sync_cursor(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn request_page(&mut self, page: usize, cx: &mut Context<Self>) {
        if !self.in_flight.insert(page) {
            return;
        }
        let (store, query, generation) = (self.store.clone(), self.query.clone(), self.generation);
        cx.spawn(async move |this, cx| {
            let request = PageRequest::offset((page * PAGE_SIZE) as u64, PAGE_SIZE as u32);
            let result = cx
                .background_spawn(async move { store.list_threads(&query, &request) })
                .await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.in_flight.remove(&page);
                this.stale.remove(&page);
                match result {
                    Ok(result) => {
                        this.pages.insert(page, Arc::new(result.threads));
                    }
                    Err(error) => {
                        tracing::error!(%error, page, "loading threads failed");
                        this.pages.insert(page, Arc::new(Vec::new()));
                    }
                }
                this.sync_cursor(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Make sure the pages covering `range` are loaded and fresh.
    fn ensure_range(&mut self, range: &Range<usize>, cx: &mut Context<Self>) {
        if range.is_empty() {
            return;
        }
        for page in (range.start / PAGE_SIZE)..=((range.end - 1) / PAGE_SIZE) {
            if !self.pages.contains_key(&page) || self.stale.contains(&page) {
                self.request_page(page, cx);
            }
        }
    }

    fn on_mailbox_event(
        &mut self,
        _mailbox: Entity<Mailbox>,
        event: &MailboxEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            MailboxEvent::QueryChanged => self.reload(cx),
            MailboxEvent::ThreadsChanged(changes)
                if self.query.scope.includes(changes.account_id) =>
            {
                self.refresh(cx);
            }
            // The first load can race account creation (onboarding).
            MailboxEvent::AccountsChanged if self.total == 0 => self.refresh(cx),
            _ => {}
        }
    }

    // ---- cursor ----

    /// Publish the cursor row to the mailbox; the reader previews it.
    fn sync_cursor(&mut self, cx: &mut Context<Self>) {
        let key = self.selected_thread().map(|thread| thread.key.clone());
        if key.is_none() && self.total > 0 {
            // The page is still loading; keep what is shown until it arrives.
            return;
        }
        self.mailbox.update(cx, |mailbox, cx| {
            mailbox.set_cursor(key.clone(), cx);
            mailbox.set_open_thread(key, cx);
        });
    }

    /// Move the cursor to `index` (clamped) and keep it in view.
    pub fn select(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.total == 0 {
            return;
        }
        let index = index.min(self.total - 1);
        if index != self.selected {
            self.selected = index;
            cx.emit(ThreadListEvent::CursorMoved(index));
        }
        self.ensure_range(&(index..index + 1), cx);
        self.sync_cursor(cx);
        self.scroll_handle
            .scroll_to_item(index, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn rows_per_page(&self, window: &Window, cx: &App) -> usize {
        let row = Theme::get(cx).row_height;
        ((window.viewport_size().height / row).floor() as usize)
            .saturating_sub(3)
            .max(1)
    }

    fn open(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(key) = self.row(index).map(|thread| thread.key.clone()) {
            cx.emit(ThreadListEvent::Opened(key));
        }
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
        self.open(self.selected, cx);
    }

    fn toggle_select(&mut self, _: &ToggleSelect, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(key) = self.selected_thread().map(|thread| thread.key.clone()) {
            self.mailbox
                .update(cx, |mailbox, cx| mailbox.toggle_selected(key, cx));
        }
    }

    /// Checks every loaded row (the owner extends this to the whole view).
    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        let mut pages: Vec<_> = self.pages.iter().collect();
        pages.sort_by_key(|(page, _)| **page);
        let keys: Vec<ThreadKey> = pages
            .into_iter()
            .flat_map(|(_, rows)| rows.iter().map(|thread| thread.key.clone()))
            .collect();
        self.mailbox
            .update(cx, |mailbox, cx| mailbox.set_selection(keys, cx));
    }

    // ---- rendering ----

    /// Returns `AnyElement` rather than `impl IntoElement`: in edition 2024 an
    /// `impl Trait` return type captures the `&self`/`cx` lifetimes, which
    /// makes the rows unusable inside the `uniform_list` closure.
    fn render_row(&self, ix: usize, focused: bool, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::get(cx);
        let is_cursor = ix == self.selected;
        let frame = div()
            .id(ix)
            .h(theme.row_height)
            .w_full()
            .flex()
            .border_b_1()
            .border_color(theme.border);
        let Some(thread) = self.row(ix) else {
            // Not loaded yet: a quiet skeleton of the same height.
            return frame
                .px(space::S4)
                .flex_col()
                .justify_center()
                .gap(space::S2)
                .child(
                    div()
                        .h(px(9.))
                        .w(px(140.))
                        .rounded_sm()
                        .bg(theme.surface_hover),
                )
                .child(
                    div()
                        .h(px(9.))
                        .w(px(260.))
                        .rounded_sm()
                        .bg(theme.surface_hover),
                )
                .into_any_element();
        };
        let mailbox = self.mailbox.read(cx);
        let account = mailbox.account(thread.key.account_id);
        let checked = mailbox.is_selected(&thread.key);
        let unified = mailbox.current_account().is_none() && mailbox.accounts().len() > 1;
        let (primary, weight) = if thread.unread {
            (theme.text, FontWeight::SEMIBOLD)
        } else {
            (theme.text_muted, FontWeight::NORMAL)
        };
        let background = if is_cursor {
            Some(if focused {
                theme.selection
            } else {
                theme.selection_inactive
            })
        } else if checked {
            Some(theme.accent_subtle)
        } else {
            None
        };
        let hover = theme.surface_hover;
        let who = format::participants(
            &thread.participants,
            thread.message_count,
            account.map(|a| a.email.as_str()),
        );
        let subject = if thread.subject.is_empty() {
            "(no subject)".to_owned()
        } else {
            thread.subject.clone()
        };
        frame
            .when_some(background, |el, color| el.bg(color))
            .when(background.is_none(), |el| {
                el.hover(move |style| style.bg(hover))
            })
            .cursor_pointer()
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                window.focus(&this.focus_handle, cx);
                this.select(ix, cx);
                if event.click_count() > 1 {
                    this.open(ix, cx);
                }
            }))
            // Account colour strip in the unified view; cursor marker otherwise.
            .child(
                div()
                    .w(px(3.))
                    .h_full()
                    .flex_none()
                    .when(is_cursor && focused, |el| el.bg(theme.accent))
                    .when(!(is_cursor && focused) && unified, |el| {
                        el.bg(account
                            .map_or(theme.border_strong, |a| theme.account_tag(a))
                            .opacity(0.55))
                    }),
            )
            // Unread dot / check mark gutter.
            .child(
                div()
                    .w(px(22.))
                    .h_full()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .map(|el| {
                        if checked {
                            el.child(Icon::new(IconName::Check).size(px(13.)).color(theme.accent))
                        } else if thread.unread {
                            el.child(div().size(px(7.)).rounded_full().bg(theme.accent))
                        } else {
                            el
                        }
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .pr(space::S3)
                    .flex()
                    .flex_col()
                    .justify_center()
                    .gap(px(3.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(space::S2)
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(text::BASE)
                                    .font_weight(weight)
                                    .text_color(primary)
                                    .child(who),
                            )
                            .when(thread.has_attachments, |el| {
                                el.child(
                                    Icon::new(IconName::Paperclip)
                                        .size(px(12.))
                                        .color(theme.text_faint),
                                )
                            })
                            .when(thread.starred, |el| {
                                el.child(
                                    Icon::new(IconName::StarFilled)
                                        .size(px(12.))
                                        .color(theme.star),
                                )
                            })
                            .child(
                                div()
                                    .flex_none()
                                    .text_size(text::XS)
                                    .text_color(if thread.unread {
                                        theme.accent
                                    } else {
                                        theme.text_faint
                                    })
                                    .child(format::list_date(thread.last_date, self.now)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .gap(space::S2)
                            .text_size(text::SM)
                            .child(
                                div()
                                    .flex_shrink(1.)
                                    .min_w_0()
                                    .truncate()
                                    .text_color(primary)
                                    .child(subject),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(theme.text_faint)
                                    .child(thread.snippet.clone()),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_header(&self, cx: &App) -> impl IntoElement + use<> {
        let theme = Theme::get(cx);
        let mailbox = self.mailbox.read(cx);
        let selected = mailbox.selection().len();
        let detail = if selected > 0 {
            format!("{selected} selected")
        } else if self.loading {
            String::new()
        } else {
            format::count_noun(self.total as u64, "conversation", "conversations")
        };
        div()
            .h(px(36.))
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .gap(space::S2)
            .px(space::S4)
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(text::BASE)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .child(mailbox.title()),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(text::XS)
                    .text_color(if selected > 0 {
                        theme.accent
                    } else {
                        theme.text_faint
                    })
                    .child(detail),
            )
    }

    fn render_empty(&self, cx: &App) -> AnyElement {
        let theme = Theme::get(cx);
        let (icon, message) = if self.loading {
            (IconName::Clock, "Loading…")
        } else if self.mailbox.read(cx).current_label_id().is_none() {
            (IconName::Search, "No conversations match this search")
        } else {
            (IconName::Check, "Nothing here")
        };
        div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(space::S2)
            .text_size(text::BASE)
            .text_color(theme.text_faint)
            .child(Icon::new(icon).size(px(22.)).color(theme.text_faint))
            .child(message)
            .into_any_element()
    }
}

impl Render for ThreadList {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let focused = self.focus_handle.is_focused(window);
        let body = if self.total == 0 {
            self.render_empty(cx)
        } else {
            uniform_list(
                "thread-rows",
                self.total,
                cx.processor(move |this, range: Range<usize>, _window, cx| {
                    this.ensure_range(&range, cx);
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
            .on_action(cx.listener(Self::toggle_select))
            .on_action(cx.listener(Self::select_all))
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.surface)
            .child(self.render_header(cx))
            .child(body)
    }
}
