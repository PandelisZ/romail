//! Bringing a conversation opened from elsewhere into the list.
//!
//! The Canvas, Home, a notification, the palette, a search hit or the AI
//! panel open a conversation in the reader; the list then selects its row
//! and scrolls it into view, so the middle pane shows where it is filed and
//! `j` / `k` go on from it. [`ThreadList::reveal_conversation`] is the one
//! way in (the shell calls it from [`crate::ui::shell::Shell::open_thread`]).
//!
//! * A row that is loaded is selected at once.
//! * A row of the view that is not loaded is found with a few one-row store
//!   reads (a binary search on the view's sort order, which is a total
//!   order; see [`rumomail_core::query`]); only its page is loaded.
//! * A conversation that is not in the view at all (another label, archived,
//!   snoozed, in Trash) switches the list to a view that holds it: its
//!   Inbox, Trash or Spam, else its most deeply nested user label, else All
//!   Mail. The reader keeps showing it meanwhile
//!   ([`crate::state::Mailbox::set_query_keeping_open`]). Search results
//!   never switch views ([`RevealIn::CurrentView`]).
//!
//! A row far off screen is brought to the middle of the list in one jump; a
//! row just off the edge scrolls the least that shows it.

use super::{DAY_HEADER_HEIGHT, PAGE_SIZE, ThreadList, ThreadListEvent, ThreadSource};
use gpui::{AppContext as _, Bounds, Context, ListOffset, Pixels, Task, px};
use rumomail_core::labels::{is_user_label, label_depth};
use rumomail_core::query::{AccountScope, MailboxView, PageRequest, ThreadQuery};
use rumomail_core::{Label, ThreadKey, ThreadSummary, Timestamp, system_labels};

/// Where a conversation may be looked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RevealIn {
    /// The current view, else a view that holds it (switching to it).
    AnyView,
    /// Only the current view (search results: the search holds them).
    CurrentView,
}

/// A view switched to for a conversation, and its row there.
pub(super) struct PendingReveal {
    pub query: ThreadQuery,
    pub index: usize,
    pub key: ThreadKey,
}

/// What the store reads found.
enum Found {
    /// Row `.0` of the current view.
    Here(usize),
    /// Row `.1` of another view.
    Elsewhere(ThreadQuery, usize),
    Nowhere,
}

/// Rows around the expected place that are read to find the conversation
/// (covers rows that moved between the reads).
const WINDOW: usize = 64;

/// Rows outside the viewport that still count as "near": revealed with the
/// least scrolling rather than brought to the middle.
const NEAR_ROWS: f32 = 3.;

impl ThreadList {
    /// Select `key`'s row and scroll it into view. The reader is expected to
    /// show `key` already (the caller set [`crate::state::Mailbox::set_open_thread`]);
    /// nothing here reloads it. See the module docs for rows that are not
    /// loaded and conversations that are not in the view.
    pub fn reveal_conversation(
        &mut self,
        key: ThreadKey,
        within: RevealIn,
        cx: &mut Context<Self>,
    ) {
        if self.aux.is_some() {
            // The Outbox, Scheduled or Contacts list: conversations again.
            // Set here first, so leaving does not preview the old cursor row.
            self.aux = None;
            super::views::MailViews::leave(cx);
        }
        match self.loaded_index(&key) {
            Some(index) => self.place_cursor(index, key, cx),
            None => {
                self.detached = true;
                self.locate(key, within, cx);
            }
        }
        cx.notify();
    }

    /// The conversation being brought into view, while its row loads.
    pub fn revealing(&self) -> Option<&ThreadKey> {
        self.revealing.as_ref()
    }

    /// The list's viewport at the last frame (window coordinates).
    pub fn viewport(&self) -> Bounds<Pixels> {
        self.list_state.viewport_bounds()
    }

    /// The row at the top of the list's viewport.
    pub fn top_row(&self) -> usize {
        self.list_state.logical_scroll_top().item_ix
    }

    /// Where `key` is among the loaded rows.
    pub(super) fn loaded_index(&self, key: &ThreadKey) -> Option<usize> {
        self.pages.iter().find_map(|(page, loaded)| {
            loaded
                .rows
                .iter()
                .position(|row| &row.key == key)
                .map(|offset| page * PAGE_SIZE + offset)
        })
    }

    /// The cursor on loaded row `index`, which holds `key`.
    fn place_cursor(&mut self, index: usize, key: ThreadKey, cx: &mut Context<Self>) {
        self.reveal_task = Task::ready(());
        self.revealing = None;
        self.locating = None;
        self.pending_reveal = None;
        self.detached = false;
        self.range = None;
        self.selected = index;
        self.cursor_key = Some(key.clone());
        self.mailbox
            .update(cx, |mailbox, cx| mailbox.set_cursor(Some(key), cx));
        self.reveal = Some(index);
        self.reveal_centered = true;
        cx.emit(ThreadListEvent::CursorMoved(index));
    }

    /// The cursor on row `index`, not loaded yet, which should hold `key`:
    /// the row is drawn as a placeholder until its page arrives, and the
    /// reader keeps `key` whatever the page holds ([`Self::settle_reveal`]).
    pub(super) fn start_at(&mut self, index: usize, key: ThreadKey) {
        self.range = None;
        self.selected = index;
        self.cursor_key = Some(key.clone());
        self.revealing = Some(key);
        self.detached = true;
        self.reveal = Some(index);
        self.reveal_centered = true;
    }

    /// Called whenever rows arrive: once the row being revealed is loaded,
    /// the cursor is on it and follows the reader again.
    pub(super) fn settle_reveal(&mut self) {
        let Some(key) = self.revealing.clone() else {
            return;
        };
        if let Some(index) = self.loaded_index(&key) {
            self.revealing = None;
            self.detached = false;
            if index != self.selected {
                self.selected = index;
                self.reveal = Some(index);
                self.reveal_centered = true;
            }
        } else if self.row(self.selected).is_some() {
            // Its page came and it is not there (it moved meanwhile): the
            // reader keeps it, the cursor stays.
            self.revealing = None;
        }
    }

    /// Look `key` up in the store (off the UI thread) and put the cursor on
    /// its row, switching views when `within` allows.
    pub(super) fn locate(&mut self, key: ThreadKey, within: RevealIn, cx: &mut Context<Self>) {
        self.pending_reveal = None;
        self.revealing = None;
        let source = self.source.clone();
        let query = self.query.clone();
        let labels: Vec<Label> = self.mailbox.read(cx).labels(key.account_id).to_vec();
        let lookup = key.clone();
        let started = query.clone();
        self.locating = Some(key.clone());
        self.reveal_task = cx.spawn(async move |this, cx| {
            let found = cx
                .background_spawn(
                    async move { find(source.as_ref(), &query, &lookup, within, &labels) },
                )
                .await;
            this.update(cx, |this, cx| {
                this.locating = None;
                // Only if the reader still shows it and the view is the same.
                if this.mailbox.read(cx).open_thread() != Some(&key) || this.query != started {
                    return;
                }
                match found {
                    Ok(Found::Here(index)) => this.reveal_at(index, key, cx),
                    Ok(Found::Elsewhere(query, index)) => {
                        this.pending_reveal = Some(PendingReveal {
                            query: query.clone(),
                            index,
                            key,
                        });
                        this.mailbox
                            .update(cx, |mailbox, cx| mailbox.set_query_keeping_open(query, cx));
                    }
                    Ok(Found::Nowhere) => {}
                    Err(error) => {
                        tracing::warn!(%error, "finding the open conversation in the list failed");
                    }
                }
                cx.notify();
            })
            .ok();
        });
    }

    /// `key` is row `index` of the current view.
    fn reveal_at(&mut self, index: usize, key: ThreadKey, cx: &mut Context<Self>) {
        if index >= self.total {
            return;
        }
        if self.row(index).is_some_and(|row| row.key == key) {
            return self.place_cursor(index, key, cx);
        }
        self.start_at(index, key.clone());
        self.idle_loads.clear();
        self.request_page(index / PAGE_SIZE, cx);
        self.mailbox
            .update(cx, |mailbox, cx| mailbox.set_cursor(Some(key), cx));
        cx.emit(ThreadListEvent::CursorMoved(index));
    }

    /// Scroll row `ix` into view for a reveal: to the middle of a list of
    /// `viewport` height when it is far off screen, else the least
    /// scrolling ([`Self::reveal_row`]). One jump either way.
    pub(super) fn reveal_row_centered(
        &mut self,
        ix: usize,
        headers: bool,
        row_height: Pixels,
        viewport: Pixels,
    ) {
        let height = |list: &Self, item: usize| {
            if headers {
                list.item_height(item, row_height)
            } else {
                row_height
            }
        };
        let top = self.list_state.logical_scroll_top();
        let near = row_height * NEAR_ROWS;
        let close = if ix < top.item_ix {
            (top.item_ix - ix) as f32 <= NEAR_ROWS
        } else {
            // Rows from the top of the viewport to the row (bounded: a row
            // more than a screen and a bit below is far whatever the
            // headers).
            let limit = (viewport / row_height).ceil() as usize + NEAR_ROWS as usize + 1;
            ix - top.item_ix <= limit && {
                let y =
                    (top.item_ix..ix).fold(-top.offset_in_item, |y, above| y + height(self, above));
                y < viewport + near
            }
        };
        if close {
            return self.reveal_row(ix, headers, row_height);
        }
        // The row's own day header is drawn above it, inside its item.
        let mut above = if headers && self.section_start(ix).is_some() {
            DAY_HEADER_HEIGHT
        } else {
            px(0.)
        };
        let goal = ((viewport - row_height) / 2.).max(px(0.));
        let mut item = ix;
        while item > 0 && above < goal {
            item -= 1;
            above += height(self, item);
        }
        self.list_state.scroll_to(ListOffset {
            item_ix: item,
            offset_in_item: (above - goal).max(px(0.)),
        });
    }
}

/// Where `key` is: in `query`, else (with [`RevealIn::AnyView`]) in the
/// first view of [`views_for`] that holds it.
fn find(
    source: &dyn ThreadSource,
    query: &ThreadQuery,
    key: &ThreadKey,
    within: RevealIn,
    labels: &[Label],
) -> rumomail_core::Result<Found> {
    let Some(summary) = source.summary(key)? else {
        return Ok(Found::Nowhere);
    };
    if let Some(index) = position(source, query, &summary)? {
        return Ok(Found::Here(index));
    }
    if within == RevealIn::CurrentView {
        return Ok(Found::Nowhere);
    }
    for view in views_for(&summary, query.scope, labels) {
        if &view == query {
            continue;
        }
        if let Some(index) = position(source, &view, &summary)? {
            return Ok(Found::Elsewhere(view, index));
        }
    }
    Ok(Found::Nowhere)
}

/// The list's order key of a row: newest first by `(sort date, account,
/// thread id)`.
fn order_key(row: &ThreadSummary) -> (Timestamp, rumomail_core::AccountId, &str) {
    (
        row.sort_date(),
        row.key.account_id,
        row.key.thread_id.as_str(),
    )
}

/// The row of `summary`'s conversation in `query`, if it is there: a binary
/// search on the order with one-row reads (about twenty for a hundred
/// thousand rows), then a read of the rows around the place found.
pub(super) fn position(
    source: &dyn ThreadSource,
    query: &ThreadQuery,
    summary: &ThreadSummary,
) -> rumomail_core::Result<Option<usize>> {
    let total = source.count(query)? as usize;
    if total == 0 {
        return Ok(None);
    }
    let target = order_key(summary);
    // The first row that does not come before the target.
    let (mut low, mut high) = (0, total);
    while low < high {
        let mid = low + (high - low) / 2;
        let page = source.page(query, &PageRequest::offset(mid as u64, 1))?;
        match page.threads.first() {
            Some(row) if order_key(row) > target => low = mid + 1,
            Some(_) => high = mid,
            None => high = mid,
        }
    }
    let from = low.saturating_sub(WINDOW / 2);
    let page = source.page(query, &PageRequest::offset(from as u64, WINDOW as u32))?;
    Ok(page
        .threads
        .iter()
        .position(|row| row.key == summary.key)
        .map(|offset| from + offset))
}

/// The views to show a conversation in when the current one does not hold
/// it, best first: its Inbox (in the same account scope when that covers
/// it, else all accounts), Trash or Spam; else its most deeply nested user
/// label (in its account), then All Mail.
pub(super) fn views_for(
    summary: &ThreadSummary,
    scope: AccountScope,
    labels: &[Label],
) -> Vec<ThreadQuery> {
    let account = summary.key.account_id;
    let scope = if scope.includes(account) {
        scope
    } else {
        AccountScope::All
    };
    let system = |id: &str| ThreadQuery::new(scope, MailboxView::label(id));
    let all_mail = system(system_labels::ALL_MAIL);
    for bin in [system_labels::TRASH, system_labels::SPAM] {
        if summary.has_label(bin) {
            return vec![system(bin)];
        }
    }
    if summary.in_inbox() {
        return vec![system(system_labels::INBOX), all_mail];
    }
    let label = labels
        .iter()
        .filter(|label| is_user_label(label) && summary.has_label(label.id.as_str()))
        .max_by_key(|label| label_depth(&label.name));
    match label {
        Some(label) => vec![
            ThreadQuery::new(
                AccountScope::One(account),
                MailboxView::Label(label.id.clone()),
            ),
            all_mail,
        ],
        None => vec![all_mail],
    }
}
