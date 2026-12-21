//! Sender groups ("Can wait", "5 people need you"): the card, and quick
//! actions on its rows.
//!
//! Each row stands for one sender and the conversations the agent put
//! behind it (`SenderEntry::threads`, often several). Its actions apply to
//! all of them, through the same [`Mailbox::dispatch`] path as the list,
//! so undo toasts, flourishes and the "need you" recount work unchanged:
//!
//! * **Hover or keyboard selection** shows ghost icon buttons on the right
//!   of the row (Unsubscribe when the mail offers it, Archive, Trash, Mark
//!   read / unread, Snooze…, Open), over a fade from the row's own
//!   background so the summary underneath never reflows.
//! * **Keys**: `j`/`k` walk the rows of the card; the list's own bindings
//!   act on the selected row (`e`, `#`, `!`, `shift-i`, `shift-u`, `s`,
//!   `=`, `h` opens the snooze picker here, `enter` opens the newest
//!   conversation), and the palette's Unsubscribe / Block commands too.
//! * **Right click**: the same actions plus "Always skip the inbox for this
//!   sender" (a Gmail filter, where the account has filters) and "Block
//!   sender" (the contact card's block: undoable, no question asked).
//! * A row that was dealt with (archived, trashed, snoozed, blocked …)
//!   slides out and collapses (Reduce Motion: it simply goes), and the
//!   card's counts follow at once. It comes back by itself when the mail
//!   does (Undo): a row stays hidden only while the cache says its
//!   conversations are out of the Inbox.
//!
//! [`Mailbox::dispatch`]: crate::state::Mailbox::dispatch

use super::blocks::{STACK_DISC, STACK_OVERLAP};
use super::{CanvasView, ThreadOp, model};
use crate::keymap::{self as km};
use crate::state::AppState;
use crate::theme::{Theme, composite, radius, space, text};
use crate::ui::components::motion::{self, Easing, Pulse};
use crate::ui::components::toast::{self, Toast};
use crate::ui::components::{Avatar, ContextMenu, IconButton, IconName, MenuItem, glass, tooltip};
use crate::ui::thread_list::picker::{self, Picker, PickerEvent, PickerItem};
use crate::ui::thread_list::snooze::SnoozePicker;
use gpui::{
    Action, AnyElement, App, Context, DismissEvent, Entity, Focusable as _, FontWeight, Hsla,
    MouseButton, MouseDownEvent, Pixels, Point, Subscription, Window, div, linear_color_stop,
    linear_gradient, prelude::*, px,
};
use rumomail_avatars::AvatarSlot;
use rumomail_canvas::blocks::{Block, SenderEntry};
use rumomail_canvas::doc::{BlockId, BlockNode};
use rumomail_core::account::{Capabilities, Feature};
use rumomail_core::filters::{FilterAction, FilterCriteria, FilterSpec};
use rumomail_core::mutation::MailAction;
use rumomail_core::unsubscribe::{UnsubscribeMethod, UnsubscribeOutcome};
use rumomail_core::{AccountId, LabelId, MessageId, ThreadKey, ThreadSummary, system_labels};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

/// A row leaving: fade and slide, then the gap closes.
const EXIT: Duration = Duration::from_millis(340);
/// How far a leaving row slides to the right.
const EXIT_SLIDE: f32 = 28.;
/// The fade from the row's background into the action buttons.
const ACTIONS_FADE: f32 = 36.;

/// A row, by its block and its sender's address (stable while the agent
/// rewrites the document around it).
pub(super) type RowKey = (BlockId, String);

/// What a row offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RowAction {
    Open,
    Archive,
    Trash,
    /// Mark read (`true`) or unread.
    Read(bool),
    Snooze,
    Unsubscribe,
    SkipInbox,
    Block,
}

impl RowAction {
    fn label(self) -> &'static str {
        match self {
            RowAction::Open => "Open",
            RowAction::Archive => "Archive",
            RowAction::Trash => "Move to Trash",
            RowAction::Read(true) => "Mark as read",
            RowAction::Read(false) => "Mark as unread",
            RowAction::Snooze => "Snooze…",
            RowAction::Unsubscribe => "Unsubscribe…",
            RowAction::SkipInbox => "Always skip the inbox for this sender",
            RowAction::Block => "Block sender",
        }
    }

    fn icon(self) -> IconName {
        match self {
            RowAction::Open => IconName::ChevronRight,
            RowAction::Archive => IconName::Archive,
            RowAction::Trash => IconName::Trash,
            RowAction::Read(true) => IconName::MailOpen,
            RowAction::Read(false) => IconName::Mail,
            RowAction::Snooze => IconName::Clock,
            RowAction::Unsubscribe => IconName::Bell,
            RowAction::SkipInbox => IconName::Filter,
            RowAction::Block => IconName::Spam,
        }
    }

    /// The key, in display form, from the effective keymap (the user's
    /// rebinding applies).
    fn keys(self) -> Option<String> {
        let name = match self {
            RowAction::Open => km::CanvasActivate.name(),
            RowAction::Archive => km::Archive.name(),
            RowAction::Trash => km::Trash.name(),
            RowAction::Read(true) => km::MarkRead.name(),
            RowAction::Read(false) => km::MarkUnread.name(),
            RowAction::Snooze => km::Snooze.name(),
            RowAction::Unsubscribe => km::Unsubscribe.name(),
            RowAction::SkipInbox => return None,
            RowAction::Block => km::BlockSender.name(),
        };
        km::display_keys_for(name)
    }

    /// The id of its hover button (and, with the row, its test selector).
    fn slug(self) -> &'static str {
        match self {
            RowAction::Open => "open",
            RowAction::Archive => "archive",
            RowAction::Trash => "trash",
            RowAction::Read(_) => "read",
            RowAction::Snooze => "snooze",
            RowAction::Unsubscribe => "unsubscribe",
            RowAction::SkipInbox => "skip-inbox",
            RowAction::Block => "block",
        }
    }
}

/// A row on its way out (or gone, until its mail comes back).
struct Exit {
    pulse: Pulse,
    threads: Vec<ThreadKey>,
    /// The cache has shown the conversations out of the Inbox since: from
    /// then on, seeing them back in it (Undo) brings the row back.
    seen_done: bool,
    /// The list has measured the card without the row.
    settled: bool,
}

struct HostedSnooze {
    view: Entity<SnoozePicker>,
    _subscriptions: [Subscription; 2],
}

struct HostedConfirm {
    view: Entity<Picker>,
    _subscriptions: [Subscription; 2],
}

/// What a newest message offering a way out of a list says.
#[derive(Clone, Debug)]
struct UnsubscribeOffer {
    message: MessageId,
    method: UnsubscribeMethod,
}

/// The view's state for sender groups.
#[derive(Default)]
pub(super) struct SenderState {
    /// The row under the pointer.
    hovered: Option<(BlockId, usize)>,
    exits: HashMap<RowKey, Exit>,
    /// Per conversation: what its newest message offers for unsubscribing
    /// (read once from the cache; `None` = nothing).
    unsubscribe: HashMap<ThreadKey, Option<UnsubscribeOffer>>,
    loading_unsubscribe: bool,
    /// Heights of rows as last laid out, for the collapse.
    heights: Rc<RefCell<HashMap<RowKey, Pixels>>>,
    menu: Option<(Entity<ContextMenu>, Subscription)>,
    snooze: Option<HostedSnooze>,
    confirm: Option<HostedConfirm>,
    /// The navigation element has the keyboard (set each frame).
    pub(super) nav_focused: bool,
}

/// "6 people · 19 messages".
fn people_count(people: usize, messages: u32) -> String {
    format!(
        "{people} {} · {messages} {}",
        if people == 1 { "person" } else { "people" },
        if messages == 1 { "message" } else { "messages" }
    )
}

fn row_key(id: &BlockId, entry: &SenderEntry) -> RowKey {
    (id.clone(), entry.email.to_ascii_lowercase())
}

/// Out of the Inbox (archived, trashed, spam) or snoozed: dealt with.
fn is_done(summary: &ThreadSummary) -> bool {
    summary.local.snoozed_until.is_some()
        || !summary
            .label_ids
            .iter()
            .any(|label| label.as_str() == system_labels::INBOX)
}

impl CanvasView {
    // ---- reading (tests and the integrator) ----

    /// The rows of the sender group at block `ix` still on show (their
    /// indices into its `senders`); rows dealt with are left out at once,
    /// while they animate away.
    pub fn shown_senders(&self, ix: usize) -> Vec<usize> {
        match self.doc.as_ref().and_then(|d| d.blocks.get(ix)) {
            Some(node) => match &node.block {
                Block::SenderStack { senders, .. } => self.shown_in(&node.id, senders),
                _ => Vec::new(),
            },
            None => Vec::new(),
        }
    }

    /// `(block, row)` of the keyboard-selected sender row.
    pub fn selected_sender(&self) -> Option<(usize, usize)> {
        if self.editing.is_some() || self.selection.is_some() {
            return None;
        }
        let node = self.cursor_block()?;
        let Block::SenderStack { senders, .. } = &node.block else {
            return None;
        };
        let shown = self.shown_in(&node.id, senders);
        let row = shown
            .iter()
            .copied()
            .find(|&i| i >= self.sub_cursor)
            .or_else(|| shown.last().copied())?;
        Some((self.cursor, row))
    }

    /// `(block, row)` under the pointer.
    pub fn hovered_sender(&self) -> Option<(usize, usize)> {
        let (id, row) = self.senders.hovered.as_ref()?;
        Some((self.doc.as_ref()?.index_of(id)?, *row))
    }

    /// What row `row` of the sender group at block `ix` offers, in the
    /// order of its hover buttons.
    pub fn sender_actions(&self, ix: usize, row: usize, cx: &App) -> Vec<RowAction> {
        match self.sender_at(ix, row) {
            Some((_, entry)) => {
                let threads = self.row_threads(&entry, cx);
                self.row_offers(&threads)
            }
            None => Vec::new(),
        }
    }

    /// The open right-click menu of a sender row.
    pub fn sender_menu(&self) -> Option<&Entity<ContextMenu>> {
        self.senders.menu.as_ref().map(|(menu, _)| menu)
    }

    /// The snooze picker opened on a sender row.
    pub fn sender_snooze_picker(&self) -> Option<&Entity<SnoozePicker>> {
        self.senders.snooze.as_ref().map(|hosted| &hosted.view)
    }

    /// The unsubscribe question opened on a sender row.
    pub fn sender_confirm(&self) -> Option<&Entity<Picker>> {
        self.senders.confirm.as_ref().map(|hosted| &hosted.view)
    }

    // ---- rows ----

    fn shown_in(&self, id: &BlockId, senders: &[SenderEntry]) -> Vec<usize> {
        senders
            .iter()
            .enumerate()
            .filter(|(_, s)| !self.senders.exits.contains_key(&row_key(id, s)))
            .map(|(i, _)| i)
            .collect()
    }

    fn sender_at(&self, ix: usize, row: usize) -> Option<(BlockId, SenderEntry)> {
        let node = self.doc.as_ref()?.blocks.get(ix)?;
        match &node.block {
            Block::SenderStack { senders, .. } => {
                Some((node.id.clone(), senders.get(row)?.clone()))
            }
            _ => None,
        }
    }

    /// Block index and row of `key` in the document as it is now.
    fn find_row(&self, key: &RowKey) -> Option<(usize, usize)> {
        let ix = self.doc.as_ref()?.index_of(&key.0)?;
        let node = &self.doc.as_ref()?.blocks[ix];
        let Block::SenderStack { senders, .. } = &node.block else {
            return None;
        };
        let row = senders
            .iter()
            .position(|s| s.email.eq_ignore_ascii_case(&key.1))?;
        Some((ix, row))
    }

    /// The row's conversations that resolve to an account here.
    fn row_threads(&self, entry: &SenderEntry, cx: &App) -> Vec<ThreadKey> {
        let mut out: Vec<ThreadKey> = Vec::new();
        for mail in &entry.threads {
            if let Some(key) = self.accounts_key(mail, cx)
                && !out.contains(&key)
            {
                out.push(key);
            }
        }
        out
    }

    /// Any of `threads` is unread (as the cache says now).
    fn row_unread(&self, threads: &[ThreadKey]) -> bool {
        threads
            .iter()
            .any(|k| self.live.get(k).is_some_and(|s| s.unread))
    }

    fn unsubscribe_offer(&self, threads: &[ThreadKey]) -> Option<(ThreadKey, UnsubscribeOffer)> {
        threads.iter().find_map(|key| {
            self.senders
                .unsubscribe
                .get(key)
                .cloned()
                .flatten()
                .map(|offer| (key.clone(), offer))
        })
    }

    fn row_offers(&self, threads: &[ThreadKey]) -> Vec<RowAction> {
        let mut offers = Vec::with_capacity(6);
        if self.unsubscribe_offer(threads).is_some() {
            offers.push(RowAction::Unsubscribe);
        }
        offers.extend([
            RowAction::Archive,
            RowAction::Trash,
            RowAction::Read(self.row_unread(threads)),
            RowAction::Snooze,
            RowAction::Open,
        ]);
        offers
    }

    /// The accounts of `threads` that can hold a Gmail filter.
    fn filter_accounts(&self, threads: &[ThreadKey], cx: &App) -> Vec<AccountId> {
        let mailbox = self.mailbox.read(cx);
        let mut out: Vec<AccountId> = Vec::new();
        for key in threads {
            if out.contains(&key.account_id) {
                continue;
            }
            if let Some(account) = mailbox.account(key.account_id)
                && Capabilities::of(&account.connection).supports(Feature::ServerFilters)
            {
                out.push(key.account_id);
            }
        }
        out
    }

    // ---- the keyboard ----

    /// `j`/`k` inside a sender group: the next row, if there is one.
    pub(super) fn step_sender(&mut self, delta: isize, cx: &mut Context<Self>) -> bool {
        let Some((ix, current)) = self.selected_sender() else {
            return false;
        };
        let shown = self.shown_senders(ix);
        let Some(at) = shown.iter().position(|&i| i == current) else {
            return false;
        };
        let next = at as isize + delta;
        if next < 0 || next as usize >= shown.len() {
            return false;
        }
        self.sub_cursor = shown[next as usize];
        cx.notify();
        true
    }

    /// The row selected on arriving at sender group `ix` from above
    /// (`delta > 0`) or below.
    pub(super) fn entry_row(&self, ix: usize, delta: isize) -> usize {
        let shown = self.shown_senders(ix);
        if delta < 0 {
            shown.last().copied().unwrap_or(0)
        } else {
            shown.first().copied().unwrap_or(0)
        }
    }

    /// The first conversation of the selected row (`enter`, and commands
    /// that run in the reader, such as reply).
    pub(super) fn selected_row_thread(&self, cx: &App) -> Option<ThreadKey> {
        let (ix, row) = self.selected_sender()?;
        let (_, entry) = self.sender_at(ix, row)?;
        self.row_threads(&entry, cx).into_iter().next()
    }

    /// A list key (`e`, `#`, `shift-u` …) on the selected row. False when
    /// no row is selected.
    pub(super) fn row_thread_op(&mut self, op: ThreadOp, cx: &mut Context<Self>) -> bool {
        let Some((ix, row)) = self.selected_sender() else {
            return false;
        };
        let Some((id, entry)) = self.sender_at(ix, row) else {
            return false;
        };
        let threads = self.row_threads(&entry, cx);
        if threads.is_empty() {
            toast::show(Toast::warning("That sender's account is not here"), cx);
            return true;
        }
        let key = row_key(&id, &entry);
        let action = match op {
            ThreadOp::Archive => MailAction::Archive {
                threads: threads.clone(),
            },
            ThreadOp::Trash => MailAction::Trash {
                threads: threads.clone(),
            },
            ThreadOp::Spam => MailAction::MarkSpam {
                threads: threads.clone(),
            },
            ThreadOp::Read(read) => MailAction::SetRead {
                threads: threads.clone(),
                read,
            },
            ThreadOp::ToggleStar => MailAction::SetStarred {
                starred: !threads
                    .iter()
                    .all(|k| self.live.get(k).is_some_and(|s| s.starred)),
                threads: threads.clone(),
            },
            ThreadOp::ToggleImportant => MailAction::SetImportant {
                important: !threads
                    .iter()
                    .all(|k| self.live.get(k).is_some_and(|s| s.important)),
                threads: threads.clone(),
            },
        };
        if matches!(op, ThreadOp::Archive | ThreadOp::Trash | ThreadOp::Spam) {
            self.start_exit(key, threads, cx);
        }
        self.mailbox
            .update(cx, |mailbox, cx| mailbox.dispatch(action, cx));
        true
    }

    /// `h`, the palette's Unsubscribe and Block on the selected row. False
    /// when no row is selected.
    pub(super) fn selected_row_action(
        &mut self,
        action: RowAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((ix, row)) = self.selected_sender() else {
            return false;
        };
        let Some((id, entry)) = self.sender_at(ix, row) else {
            return false;
        };
        self.row_action(row_key(&id, &entry), action, window, cx);
        true
    }

    // ---- acting ----

    /// Do `action` on the row `key` (a hover button, a menu item, a key).
    pub(super) fn row_action(
        &mut self,
        key: RowKey,
        action: RowAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((ix, row)) = self.find_row(&key) else {
            return;
        };
        let Some((_, entry)) = self.sender_at(ix, row) else {
            return;
        };
        self.selection = None;
        self.cursor = ix;
        self.sub_cursor = row;
        let threads = self.row_threads(&entry, cx);
        if threads.is_empty() {
            toast::show(Toast::warning("That sender's account is not here"), cx);
            return;
        }
        let dispatch = |this: &mut Self, action: MailAction, cx: &mut Context<Self>| {
            this.mailbox
                .update(cx, |mailbox, cx| mailbox.dispatch(action, cx));
        };
        match action {
            RowAction::Open => self.open_thread(threads[0].clone(), cx),
            RowAction::Archive => {
                self.start_exit(key, threads.clone(), cx);
                dispatch(self, MailAction::Archive { threads }, cx);
            }
            RowAction::Trash => {
                self.start_exit(key, threads.clone(), cx);
                dispatch(self, MailAction::Trash { threads }, cx);
            }
            RowAction::Read(read) => dispatch(self, MailAction::SetRead { threads, read }, cx),
            RowAction::Snooze => self.open_row_snooze(key, threads, window, cx),
            RowAction::Unsubscribe => self.confirm_unsubscribe(key, &entry, threads, window, cx),
            RowAction::SkipInbox => self.skip_inbox(key, &entry, threads, cx),
            RowAction::Block => self.block_row(key, &entry, threads, cx),
        }
        cx.notify();
    }

    /// Start `key` leaving: the counts drop now, the row animates out.
    fn start_exit(&mut self, key: RowKey, threads: Vec<ThreadKey>, cx: &mut Context<Self>) {
        let mut pulse = Pulse::new(EXIT);
        pulse.trigger(motion::now(cx), motion::prefs(cx).reduce_motion);
        self.senders.hovered = None;
        self.senders.exits.insert(
            key,
            Exit {
                pulse,
                threads,
                seen_done: false,
                settled: false,
            },
        );
        cx.notify();
    }

    /// Bring a row back at once (its action failed).
    fn cancel_exit(&mut self, key: &RowKey, cx: &mut Context<Self>) {
        if self.senders.exits.remove(key).is_some() {
            if let Some((ix, _)) = self.find_row(key) {
                self.list.remeasure_items(ix..ix + 1);
            }
            cx.notify();
        }
    }

    /// After the cache was read again: rows whose mail is back in the
    /// Inbox (Undo) come back.
    pub(super) fn settle_sender_exits(&mut self, cx: &mut Context<Self>) {
        let mut back = Vec::new();
        for (key, exit) in self.senders.exits.iter_mut() {
            let done = exit
                .threads
                .iter()
                .all(|k| self.live.get(k).is_none_or(is_done));
            if done {
                exit.seen_done = true;
            } else if exit.seen_done {
                back.push(key.clone());
            }
        }
        for key in back {
            self.cancel_exit(&key, cx);
        }
    }

    /// Per frame, before the list is laid out: rows leaving need the card
    /// measured again (and frames) until they are gone.
    pub(super) fn animate_sender_exits(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.senders.exits.is_empty() {
            return;
        }
        let now = motion::now(cx);
        let mut blocks: Vec<BlockId> = Vec::new();
        let mut moving = false;
        for ((block, _), exit) in self.senders.exits.iter_mut() {
            if exit.pulse.active(now) {
                moving = true;
                blocks.push(block.clone());
            } else if !exit.settled {
                exit.settled = true;
                blocks.push(block.clone());
            }
        }
        if let Some(doc) = &self.doc {
            for id in blocks {
                if let Some(ix) = doc.index_of(&id) {
                    self.list.remeasure_items(ix..ix + 1);
                }
            }
        }
        if moving {
            window.request_animation_frame();
        }
    }

    // ---- snooze ----

    fn open_row_snooze(
        &mut self,
        key: RowKey,
        threads: Vec<ThreadKey>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_sender_layers(window, cx);
        let subjects: Vec<String> = threads
            .iter()
            .filter_map(|k| self.live.get(k).map(|s| s.subject.clone()))
            .collect();
        let view = cx.new(|cx| {
            let mut picker = SnoozePicker::new(threads.clone(), window, cx);
            picker.set_subjects(&subjects, cx);
            picker
        });
        // Choosing a time snoozes (the picker dispatches it): the row goes.
        let inner = view.read(cx).picker().clone();
        let subscriptions = [
            cx.subscribe(&inner, move |this, _, event: &PickerEvent, cx| {
                if let PickerEvent::Chosen { .. } = event {
                    this.start_exit(key.clone(), threads.clone(), cx);
                }
            }),
            cx.subscribe_in(&view, window, |this, _, _: &DismissEvent, window, cx| {
                this.close_sender_layers(window, cx);
            }),
        ];
        window.focus(&view.focus_handle(cx), cx);
        self.senders.snooze = Some(HostedSnooze {
            view,
            _subscriptions: subscriptions,
        });
        cx.notify();
    }

    fn close_sender_layers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let had = self.senders.snooze.take().is_some() | self.senders.confirm.take().is_some();
        if had {
            self.focus_nav(window, cx);
            cx.notify();
        }
    }

    // ---- unsubscribe ----

    /// Read, once per conversation, what the sender groups' mail offers
    /// for unsubscribing (the `List-Unsubscribe` header, parsed at sync).
    pub(super) fn load_unsubscribe_offers(&mut self, cx: &mut Context<Self>) {
        if self.senders.loading_unsubscribe {
            return;
        }
        let Some(doc) = &self.doc else {
            return;
        };
        let accounts = self.mailbox.read(cx).accounts().to_vec();
        let mut keys: Vec<ThreadKey> = Vec::new();
        for node in &doc.blocks {
            if let Block::SenderStack { senders, .. } = &node.block {
                for mail in senders.iter().flat_map(|s| s.threads.iter()) {
                    if let Some(key) = model::thread_key(mail, &accounts)
                        && !self.senders.unsubscribe.contains_key(&key)
                        && !keys.contains(&key)
                    {
                        keys.push(key);
                    }
                }
            }
        }
        if keys.is_empty() {
            return;
        }
        self.senders.loading_unsubscribe = true;
        let store = AppState::store(cx);
        cx.spawn(async move |this, cx| {
            let offers = cx
                .background_spawn(async move {
                    keys.into_iter()
                        .map(|key| {
                            let offer = store.get_thread(&key).ok().flatten().and_then(|thread| {
                                thread
                                    .messages
                                    .iter()
                                    .rev()
                                    .filter(|entry| !entry.message.is_draft())
                                    .find_map(|entry| {
                                        let method =
                                            entry.message.unsubscribe.as_ref()?.method()?;
                                        Some(UnsubscribeOffer {
                                            message: entry.message.id.clone(),
                                            method,
                                        })
                                    })
                            });
                            (key, offer)
                        })
                        .collect::<Vec<_>>()
                })
                .await;
            this.update(cx, |this, cx| {
                this.senders.loading_unsubscribe = false;
                this.senders.unsubscribe.extend(offers);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Unsubscribing sends something on the user's behalf: ask first, as
    /// the reader does.
    fn confirm_unsubscribe(
        &mut self,
        key: RowKey,
        entry: &SenderEntry,
        threads: Vec<ThreadKey>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((thread, offer)) = self.unsubscribe_offer(&threads) else {
            toast::show(
                Toast::new("This sender's mail does not offer a way to unsubscribe"),
                cx,
            );
            return;
        };
        self.close_sender_layers(window, cx);
        let who = entry
            .name
            .clone()
            .unwrap_or_else(|| model::name_from_email(&entry.email));
        let title = format!("Unsubscribe from {who}?");
        let explanation = crate::ui::reader::extras::unsubscribe_explanation(&offer.method);
        let archived = match threads.len() {
            1 => "archives the conversation".to_owned(),
            n => format!("archives the {n} conversations"),
        };
        let items = vec![
            PickerItem::new("Unsubscribe", format!("{explanation}, and {archived}"))
                .icon(IconName::Bell),
            PickerItem::new("Cancel", "Nothing is sent").icon(IconName::Close),
        ];
        let view = cx.new(|cx| {
            Picker::new(title.clone(), items, window, cx)
                .confirm_hint("confirm")
                .empty_text("Nothing matches")
                .question(title)
        });
        let subscriptions = [
            cx.subscribe(&view, move |this, _, event: &PickerEvent, cx| {
                if let PickerEvent::Chosen { index: 0, .. } = event {
                    this.unsubscribe_now(
                        key.clone(),
                        thread.clone(),
                        offer.message.clone(),
                        threads.clone(),
                        cx,
                    );
                }
            }),
            cx.subscribe_in(&view, window, |this, _, _: &DismissEvent, window, cx| {
                this.close_sender_layers(window, cx);
            }),
        ];
        window.focus(&view.focus_handle(cx), cx);
        self.senders.confirm = Some(HostedConfirm {
            view,
            _subscriptions: subscriptions,
        });
        cx.notify();
    }

    /// Send the unsubscribe request and archive the row's mail (Undo
    /// brings the mail back; the request itself cannot be taken back).
    fn unsubscribe_now(
        &mut self,
        key: RowKey,
        thread: ThreadKey,
        message: MessageId,
        threads: Vec<ThreadKey>,
        cx: &mut Context<Self>,
    ) {
        self.start_exit(key, threads.clone(), cx);
        self.mailbox.update(cx, |mailbox, cx| {
            mailbox.dispatch(MailAction::Archive { threads }, cx)
        });
        let service = AppState::service(cx);
        cx.spawn(async move |_, cx| {
            let result = cx
                .background_spawn(async move {
                    service.unsubscribe(&thread, &message, &rumomail_core::CancelToken::new())
                })
                .await;
            cx.update(|cx| {
                let toast = match result {
                    Ok(UnsubscribeOutcome::Requested) => Toast::new("Unsubscribe request sent"),
                    Ok(UnsubscribeOutcome::MailQueued) => Toast::new("Unsubscribe email queued"),
                    Ok(UnsubscribeOutcome::OpenPage { url }) => {
                        // From a mail header: only http(s), and only after
                        // the user confirmed.
                        if crate::ui::reader::is_safe_link(&url) {
                            cx.open_url(&url);
                            Toast::new("Finish unsubscribing in your browser")
                        } else {
                            Toast::error("The unsubscribe link of this message is not usable")
                        }
                    }
                    Err(error) => Toast::error(format!("Could not unsubscribe: {error}")),
                };
                toast::show(toast, cx);
            });
        })
        .detach();
    }

    // ---- filters and blocking ----

    /// A Gmail filter that keeps the sender's new mail out of the Inbox,
    /// and their mail here archived.
    fn skip_inbox(
        &mut self,
        key: RowKey,
        entry: &SenderEntry,
        threads: Vec<ThreadKey>,
        cx: &mut Context<Self>,
    ) {
        let accounts = self.filter_accounts(&threads, cx);
        if accounts.is_empty() {
            toast::show(
                Toast::new(
                    "Filters need an account connected with \"Sign in with Google\"; \
                     Block sender works everywhere",
                ),
                cx,
            );
            return;
        }
        let spec = FilterSpec {
            criteria: FilterCriteria {
                from: Some(entry.email.trim().to_ascii_lowercase()),
                ..FilterCriteria::default()
            },
            action: FilterAction {
                add_label_ids: Vec::new(),
                remove_label_ids: vec![LabelId::new(system_labels::INBOX)],
                forward: None,
            },
        };
        if let Err(error) = spec.validate() {
            toast::show(Toast::error(error.to_string()), cx);
            return;
        }
        self.start_exit(key, threads.clone(), cx);
        self.mailbox.update(cx, |mailbox, cx| {
            mailbox.dispatch(MailAction::Archive { threads }, cx)
        });
        let service = AppState::service(cx);
        let email = entry.email.clone();
        cx.spawn(async move |_, cx| {
            let result = cx
                .background_spawn(async move {
                    accounts
                        .iter()
                        .map(|&account| service.create_filter(account, &spec).map(|_| ()))
                        .collect::<rumomail_core::Result<Vec<()>>>()
                })
                .await;
            cx.update(|cx| {
                toast::show(
                    match result {
                        Ok(_) => Toast::new(format!("New mail from {email} will skip the Inbox"))
                            .icon(IconName::Filter),
                        Err(error) => Toast::error(format!("Could not add the filter: {error}")),
                    },
                    cx,
                );
            });
        })
        .detach();
    }

    /// The contact card's Block: the address is blocked in the row's
    /// accounts and its Inbox mail goes to Trash, in one undoable step.
    fn block_row(
        &mut self,
        key: RowKey,
        entry: &SenderEntry,
        threads: Vec<ThreadKey>,
        cx: &mut Context<Self>,
    ) {
        let mut accounts: Vec<AccountId> = Vec::new();
        for thread in &threads {
            if !accounts.contains(&thread.account_id) {
                accounts.push(thread.account_id);
            }
        }
        let who = entry.name.clone().unwrap_or_else(|| entry.email.clone());
        let email = entry.email.clone();
        self.start_exit(key.clone(), threads, cx);
        let service = AppState::service(cx);
        let mailbox = self.mailbox.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { service.block_contact(&email, &accounts) })
                .await;
            this.update(cx, |this, cx| match result {
                Ok(block) => {
                    let message = crate::ui::thread_list::views::block_toast_text(&who, &block);
                    let undoable = !block.blocked.is_empty() || block.trashed.is_some();
                    if undoable {
                        mailbox.update(cx, |mailbox, _| mailbox.push_block_undo(block));
                    }
                    let toast = Toast::new(message).icon(IconName::Spam);
                    toast::show(
                        if undoable {
                            toast.action("Undo", "z", Box::new(km::Undo))
                        } else {
                            toast
                        },
                        cx,
                    );
                }
                Err(error) => {
                    this.cancel_exit(&key, cx);
                    toast::show(Toast::error(format!("Could not block {who}: {error}")), cx);
                }
            })
            .ok();
        })
        .detach();
    }

    // ---- the menu ----

    fn open_row_menu(
        &mut self,
        key: RowKey,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((ix, row)) = self.find_row(&key) else {
            return;
        };
        let Some((_, entry)) = self.sender_at(ix, row) else {
            return;
        };
        self.commit_edit(cx);
        self.selection = None;
        self.cursor = ix;
        self.sub_cursor = row;
        self.focus_nav(window, cx);
        let threads = self.row_threads(&entry, cx);
        let offers = self.row_offers(&threads);
        let can_filter = !self.filter_accounts(&threads, cx).is_empty();
        let this = cx.weak_entity();
        let item = |action: RowAction| {
            let this = this.clone();
            let key = key.clone();
            let mut item =
                MenuItem::new(action.label())
                    .icon(action.icon())
                    .on_select(move |window, cx| {
                        this.update(cx, |view, cx| {
                            view.row_action(key.clone(), action, window, cx)
                        })
                        .ok();
                    });
            if let Some(keys) = action.keys() {
                item = item.keys(keys);
            }
            item
        };
        let read = offers
            .iter()
            .copied()
            .find(|a| matches!(a, RowAction::Read(_)))
            .unwrap_or(RowAction::Read(true));
        let unsubscribe = offers.contains(&RowAction::Unsubscribe);
        let menu = ContextMenu::build(position, window, cx, move |menu| {
            let menu = menu
                .item(item(RowAction::Open))
                .separator()
                .item(item(RowAction::Archive))
                .item(item(RowAction::Trash))
                .item(item(read))
                .item(item(RowAction::Snooze))
                .separator();
            let menu = if unsubscribe {
                menu.item(item(RowAction::Unsubscribe))
            } else {
                menu
            };
            menu.item(item(RowAction::SkipInbox).disabled(!can_filter))
                .item(item(RowAction::Block).danger())
        });
        let subscription = cx.subscribe(&menu, |this, _, _: &DismissEvent, cx| {
            this.senders.menu = None;
            cx.notify();
        });
        self.senders.menu = Some((menu, subscription));
        cx.notify();
    }

    /// The menu and dialogs opened on sender rows, for the view's root.
    pub(super) fn render_sender_layers(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut layers = Vec::new();
        if let Some((menu, _)) = &self.senders.menu {
            layers.push(menu.clone().into_any_element());
        }
        let content: Option<gpui::AnyView> = self
            .senders
            .snooze
            .as_ref()
            .map(|hosted| hosted.view.clone().into())
            .or_else(|| {
                self.senders
                    .confirm
                    .as_ref()
                    .map(|hosted| hosted.view.clone().into())
            });
        if let Some(content) = content {
            let this = cx.weak_entity();
            layers.push(picker::window_layer(
                content,
                move |window, cx| {
                    this.update(cx, |view, cx| view.close_sender_layers(window, cx))
                        .ok();
                },
                window,
                cx,
            ));
        }
        layers
    }

    // ---- drawing ----

    pub(super) fn render_senders(
        &mut self,
        ix: usize,
        node: &BlockNode,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Block::SenderStack { title, senders } = &node.block else {
            return div().into_any_element();
        };
        let id = node.id.clone();
        let shown = self.shown_in(&id, senders);
        // Up to four overlapping discs, the last a "+N" for the rest. Each
        // is round (logos inset on their plate, nothing cut off) and ringed
        // in the card's own colour, so neighbours stay apart.
        let (stacked, more) = model::avatar_stack(shown.len());
        let ring = theme.surface_raised;
        let disc = px(STACK_DISC);
        let stack = div()
            .flex_none()
            .flex()
            .items_center()
            .children(shown.iter().take(stacked).enumerate().map(|(n, &i)| {
                let s = &senders[i];
                div().when(n > 0, |el| el.ml(px(-STACK_OVERLAP))).child(
                    Avatar::new(
                        s.name
                            .clone()
                            .unwrap_or_else(|| model::name_from_email(&s.email)),
                    )
                    .email(s.email.clone())
                    .size(disc)
                    .slot(AvatarSlot::ReaderHeader)
                    .outline(ring)
                    .round()
                    .edge(theme.border),
                )
            }))
            .when_some(more, |el, more| {
                let ring_width = crate::ui::components::avatar::outline_width(disc);
                el.child(
                    div()
                        .ml(px(-STACK_OVERLAP))
                        .size(disc)
                        .rounded_full()
                        .bg(ring)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .size(disc - ring_width * 2.)
                                .rounded_full()
                                .bg(composite(theme.surface_active, ring))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(text::XS)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.text_muted)
                                .child(format!("+{more}")),
                        ),
                )
            });
        let people = shown.len();
        let total: u32 = shown.iter().map(|&i| senders[i].count).sum();

        let now = motion::now(cx);
        let selected = self
            .selected_sender()
            .filter(|(block, _)| *block == ix)
            .map(|(_, row)| row);
        let hovered = self
            .senders
            .hovered
            .as_ref()
            .filter(|(block, _)| *block == id)
            .map(|(_, row)| *row);
        let mut rendered: Vec<(RowKey, bool)> = Vec::new();
        let mut rows: Vec<AnyElement> = Vec::new();
        for (i, s) in senders.iter().enumerate() {
            let key = row_key(&id, s);
            let leaving = match self.senders.exits.get(&key) {
                Some(exit) => match exit.pulse.progress(now) {
                    Some(t) => Some(t),
                    None => continue,
                },
                None => None,
            };
            let row = self.render_sender_row(
                ix,
                i,
                s,
                key.clone(),
                leaving.is_none() && selected == Some(i),
                leaving.is_none() && hovered == Some(i),
                theme,
                cx,
            );
            let row = match leaving {
                Some(t) => {
                    let fade = Easing::EaseOut.apply(t / 0.6);
                    let collapse = Easing::EaseInOut.apply((t - 0.35) / 0.65);
                    let height = self.senders.heights.borrow().get(&key).copied();
                    div()
                        .overflow_hidden()
                        .opacity(1. - fade)
                        .when_some(height, |el, h| el.h(h * (1. - collapse)))
                        .child(div().relative().left(px(fade * EXIT_SLIDE)).child(row))
                        .into_any_element()
                }
                None => row,
            };
            rendered.push((key, leaving.is_some()));
            rows.push(row);
        }
        let heights = self.senders.heights.clone();
        let body = if rows.is_empty() {
            div()
                .px(space::S2)
                .py(space::S3)
                .flex()
                .items_center()
                .gap(space::S2)
                .text_size(text::BASE)
                .text_color(theme.text_faint)
                .child(
                    crate::ui::components::Icon::new(IconName::Check)
                        .size(px(14.))
                        .color(theme.success),
                )
                .child("All dealt with")
                .into_any_element()
        } else {
            div()
                .py(space::S1)
                .flex()
                .flex_col()
                .children(rows)
                .on_children_prepainted(move |bounds, _, _| {
                    let mut heights = heights.borrow_mut();
                    for ((key, leaving), bounds) in rendered.iter().zip(bounds) {
                        if !leaving {
                            heights.insert(key.clone(), bounds.size.height);
                        }
                    }
                })
                .into_any_element()
        };
        glass::card(cx)
            .w_full()
            .px(space::S2)
            .pt(space::S3)
            .pb(space::S2)
            .flex()
            .flex_col()
            .child(
                div()
                    .px(space::S2)
                    .pb(space::S3)
                    .flex()
                    .items_center()
                    .gap(space::S3)
                    .child(stack)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .text_size(text::BODY)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .child(title.clone().unwrap_or_else(|| "People".to_owned())),
                            )
                            .child(
                                div()
                                    .debug_selector(move || format!("canvas-senders-count-{ix}"))
                                    .text_size(text::SM)
                                    .text_color(theme.text_faint)
                                    .child(people_count(people, total)),
                            ),
                    ),
            )
            .child(glass::hairline(cx))
            .child(body)
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_sender_row(
        &mut self,
        ix: usize,
        i: usize,
        s: &SenderEntry,
        key: RowKey,
        selected: bool,
        hovered: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let name = s
            .name
            .clone()
            .unwrap_or_else(|| model::name_from_email(&s.email));
        let email = s.email.clone();
        let block = key.0.clone();
        let background = if selected {
            Some(if self.senders.nav_focused {
                theme.selection
            } else {
                theme.selection_inactive
            })
        } else if hovered {
            Some(theme.surface_hover)
        } else {
            None
        };
        let actions = (selected || hovered).then(|| {
            let threads = self.row_threads(s, cx);
            let offers = self.row_offers(&threads);
            // The fade starts from what the row looks like (its fill over
            // the card), so it blends in with no seam.
            let fill = composite(
                background.unwrap_or(theme.surface_hover),
                theme.surface_raised,
            );
            self.render_row_actions(ix, i, &key, &offers, fill, cx)
        });
        let open_key = key.clone();
        let menu_key = key.clone();
        div()
            .id(("sender", i))
            .debug_selector(move || format!("canvas-sender-{ix}-{i}"))
            .relative()
            .flex()
            .items_start()
            .gap(space::S3)
            .px(space::S2)
            .py(space::S2)
            .rounded(radius::CONTROL)
            .when_some(background, |el, bg| el.bg(bg))
            .when(background.is_none(), |el| {
                el.hover(|el| el.bg(theme.surface_hover))
            })
            .cursor_pointer()
            .child(
                Avatar::new(name.clone())
                    .email(email.clone())
                    .size(px(26.))
                    .slot(AvatarSlot::CanvasStack)
                    .edge(theme.border),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap(space::S2)
                            .child(
                                div()
                                    .id("name")
                                    .text_size(text::BODY)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .hover(|el| el.text_color(theme.accent_text))
                                    .child(name)
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.stop_propagation();
                                        cx.emit(super::CanvasViewEvent::OpenContact(email.clone()));
                                    })),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(text::SM)
                                    .text_color(theme.text_faint)
                                    .child(s.email.clone()),
                            ),
                    )
                    .when(!s.summary.is_empty(), |el| {
                        el.child(
                            div()
                                .text_size(text::BASE)
                                .line_height(px(19.))
                                .text_color(theme.text_muted)
                                .child(self.spans(("sender-summary", i), &s.summary, cx)),
                        )
                    }),
            )
            .when_some(model::count_badge(s.count), |el, count| {
                el.child(
                    div()
                        .id("count")
                        .flex_none()
                        .min_w(px(22.))
                        .h(px(20.))
                        .px(space::S1_5)
                        .rounded_full()
                        .bg(theme.surface_active)
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(text::XS)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.text_muted)
                        .tooltip(tooltip::text(format!("{count} messages"), None))
                        .child(count),
                )
            })
            .children(actions)
            .on_hover(cx.listener(move |this, over: &bool, _, cx| {
                let row = (block.clone(), i);
                let now = if *over {
                    Some(row)
                } else if this.senders.hovered.as_ref() == Some(&row) {
                    None
                } else {
                    this.senders.hovered.clone()
                };
                if now != this.senders.hovered {
                    this.senders.hovered = now;
                    cx.notify();
                }
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.open_row_menu(menu_key.clone(), event.position, window, cx);
                }),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.row_action(open_key.clone(), RowAction::Open, window, cx);
            }))
            .into_any_element()
    }

    /// The row's buttons, on the right over a fade from `fill` (the row's
    /// own opaque colour), so nothing under them moves.
    fn render_row_actions(
        &self,
        ix: usize,
        i: usize,
        key: &RowKey,
        offers: &[RowAction],
        fill: Hsla,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let buttons = offers.iter().copied().map(|action| {
            let key = key.clone();
            let keys = action.keys();
            let slug = action.slug();
            div()
                .debug_selector(move || format!("canvas-sender-{slug}-{ix}-{i}"))
                .child(
                    IconButton::new(slug, action.icon())
                        .tooltip(
                            match action {
                                RowAction::Unsubscribe => "Unsubscribe and archive…",
                                RowAction::Read(true) => "Mark read",
                                RowAction::Read(false) => "Mark unread",
                                RowAction::Trash => "Trash",
                                other => other.label(),
                            },
                            keys.as_deref(),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.row_action(key.clone(), action, window, cx);
                        })),
                )
        });
        div()
            .id("sender-actions")
            .debug_selector(move || format!("canvas-sender-actions-{ix}-{i}"))
            .absolute()
            .top_0()
            .bottom_0()
            .right_0()
            .flex()
            .rounded_r(radius::CONTROL)
            // A click between buttons is not a click on the row.
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(div().w(px(ACTIONS_FADE)).h_full().bg(linear_gradient(
                90.,
                linear_color_stop(fill.opacity(0.), 0.),
                linear_color_stop(fill, 1.),
            )))
            .child(
                div()
                    .h_full()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .pr(space::S1_5)
                    .rounded_r(radius::CONTROL)
                    .bg(fill)
                    .children(buttons),
            )
            .into_any_element()
    }
}
