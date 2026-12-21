//! Bulk actions on a day section of the list: "Today", "Yesterday",
//! "Thursday 17 December", "November".
//!
//! While the pointer is over a section's header (the sticky copy at the top
//! of the list included), small buttons appear on its right, in the
//! header's own height: check the section's conversations, mark them read
//! (unread when all of them are), archive them, and "…" for the rest. A right
//! click on the header opens the same menu as "…": Select Conversations,
//! Archive, Move to Trash, Snooze…, Label…, Move to…, Mark as Read / Unread,
//! Star / Unstar. The palette's "Select day" checks the conversations of the
//! cursor's section. A section whose conversations are all checked keeps
//! its buttons showing (its check button then unchecks them), so the
//! keyboard path shows the same thing as the pointer.
//!
//! ## What "the section" is
//!
//! Every conversation of the current view filed under that section, not
//! only the rows that happen to be loaded: the list reads pages lazily
//! ([`super::PAGE_SIZE`] rows at a time). When the whole section is in
//! loaded, up-to-date pages (both of its ends are seen, next to a row of
//! another section or at an end of the list) it is taken from them at once.
//! Otherwise the store is read in the background from the section's row
//! outwards ([`read_section`]), the way `cmd-a` reads the whole view, until
//! a row of another section is met on each side. At most
//! [`super::SELECT_ALL_LIMIT`] conversations are acted on; past that a toast
//! says only the first ones were.
//!
//! ## How the actions are applied
//!
//! Archive, Trash, Read / Unread and Star are one [`MailAction`] on the
//! section's conversations, sent through [`crate::state::Mailbox::dispatch`]
//! like every other bulk action: one entry for Undo (`z`, `cmd-z`, the
//! toast's button), the usual toast ("Archived … (7 conversations)"), the
//! activity log and the outbox. The pickers (Snooze, Label, Move) act on
//! the checked conversations, so for those (and for Select) the section's
//! conversations are checked first and then the picker opens.

use super::{
    DAY_HEADER_HEIGHT, PAGE_SIZE, SELECT_ALL_LIMIT, ThreadList, ThreadSource, days::DayGroup,
    label_picker::PickerKind,
};
use crate::format;
use crate::keymap::{SelectDay, Snooze};
use crate::theme::{Theme, space, text};
use crate::ui::a11y::{self, Accessible as _};
use crate::ui::components::toast::{self, Toast};
use crate::ui::components::{ContextMenu, IconButton, IconName, MenuItem};
use gpui::{
    AnyElement, ClickEvent, Context, DismissEvent, FontWeight, MouseButton, MouseDownEvent, Pixels,
    Point, SharedString, Window, div, prelude::*, px,
};
use rumomail_core::mutation::MailAction;
use rumomail_core::query::{PageRequest, ThreadQuery};
use rumomail_core::{ThreadKey, ThreadSummary, Timestamp};
use std::ops::Range;

/// Where a day header is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HeaderSpot {
    /// Above the first row of its section, row `ix`.
    Row(usize),
    /// Stuck at the top of the list.
    Sticky,
}

impl HeaderSpot {
    /// The end of the debug names of this header's buttons
    /// (`day-archive-4`, `day-archive-sticky`).
    fn suffix(self) -> String {
        match self {
            HeaderSpot::Row(ix) => ix.to_string(),
            HeaderSpot::Sticky => "sticky".to_owned(),
        }
    }
}

/// A day section to act on: one of its rows and the section.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DaySection {
    /// A row filed under `group` (the header's row, or the top row under
    /// the sticky header).
    pub anchor: usize,
    pub group: DayGroup,
}

/// What a header's buttons and menu do with its section's conversations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DayAction {
    /// Check them (the multi-selection becomes exactly the section).
    Select,
    Archive,
    Trash,
    MarkRead,
    MarkUnread,
    /// Star them, or unstar them when every one is starred.
    ToggleStar,
    Snooze,
    Label,
    MoveTo,
}

/// What the loaded rows of a section say, for the buttons' labels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SectionState {
    any_unread: bool,
    all_starred: bool,
}

impl ThreadList {
    /// The header the pointer is over (tests).
    pub fn hovered_header(&self) -> Option<HeaderSpot> {
        self.hovered_header
    }

    /// The section a header stands for: the one starting at its row, or the
    /// one shown by the sticky header. `None` when that header is not drawn.
    pub fn header_section(&self, spot: HeaderSpot, cx: &gpui::App) -> Option<DaySection> {
        if !self.day_headers_shown(cx) {
            return None;
        }
        match spot {
            HeaderSpot::Row(ix) => self
                .section_start(ix)
                .map(|group| DaySection { anchor: ix, group }),
            HeaderSpot::Sticky => self.sticky_section,
        }
    }

    /// The section of the cursor row (the palette's "Select day").
    pub fn cursor_section(&self) -> Option<DaySection> {
        if self.aux.is_some() {
            return None;
        }
        let group = self.row_display(self.selected)?.day?;
        Some(DaySection {
            anchor: self.selected,
            group,
        })
    }

    /// The rows of `section` reachable through loaded pages from its anchor,
    /// and whether that is all of it: both ends were seen (a row of another
    /// section, or an end of the list) and no page on the way predates the
    /// last change.
    fn loaded_section(&self, section: DaySection) -> (Range<usize>, bool) {
        let in_section = |ix: usize| {
            self.row_display(ix)
                .map(|row| row.day == Some(section.group))
        };
        if in_section(section.anchor) != Some(true) {
            return (section.anchor..section.anchor, false);
        }
        let mut complete = true;
        let mut start = section.anchor;
        while start > 0 {
            match in_section(start - 1) {
                Some(true) => start -= 1,
                Some(false) => break,
                None => {
                    complete = false;
                    break;
                }
            }
        }
        let mut end = section.anchor + 1;
        while end < self.total {
            match in_section(end) {
                Some(true) => end += 1,
                Some(false) => break,
                None => {
                    complete = false;
                    break;
                }
            }
        }
        // The rows that bound it count too: they say where it ends.
        let first_page = start.saturating_sub(1) / PAGE_SIZE;
        let last_page = end.min(self.total.saturating_sub(1)) / PAGE_SIZE;
        if (first_page..=last_page).any(|page| self.stale.contains(&page)) {
            complete = false;
        }
        (start..end, complete)
    }

    fn section_state(&self, section: DaySection) -> SectionState {
        let (rows, _) = self.loaded_section(section);
        let mut any_unread = false;
        let mut all_starred = !rows.is_empty();
        for ix in rows {
            if let Some(thread) = self.row(ix) {
                any_unread |= thread.unread;
                all_starred &= thread.starred;
            }
        }
        SectionState {
            any_unread,
            all_starred,
        }
    }

    /// Whether the checked conversations are exactly the ones a day action
    /// checked for `group` (nothing changed them since).
    fn day_selected(&self, group: DayGroup, cx: &gpui::App) -> bool {
        self.day_selection.as_ref().is_some_and(|(at, keys)| {
            *at == group && !keys.is_empty() && self.mailbox.read(cx).selection() == keys.as_slice()
        })
    }

    /// The pointer entered or left a header.
    fn on_header_hover(&mut self, spot: HeaderSpot, hovered: bool, cx: &mut Context<Self>) {
        let now = if hovered {
            Some(spot)
        } else if self.hovered_header == Some(spot) {
            None
        } else {
            self.hovered_header
        };
        if now != self.hovered_header {
            self.hovered_header = now;
            cx.notify();
        }
    }

    /// A header's button or menu item: act on its section.
    pub fn act_on_header(
        &mut self,
        spot: HeaderSpot,
        action: DayAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(section) = self.header_section(spot, cx) {
            self.act_on_section(section, action, window, cx);
        }
    }

    /// Do `action` to every conversation of `section` (see the module
    /// docs): at once when the section is loaded, else after reading it.
    pub fn act_on_section(
        &mut self,
        section: DaySection,
        action: DayAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.aux.is_some() {
            return;
        }
        window.focus(&self.focus_handle, cx);
        if action == DayAction::Select && self.day_selected(section.group, cx) {
            // The check button again: uncheck.
            self.day_selection = None;
            self.mailbox
                .update(cx, |mailbox, cx| mailbox.set_selection(Vec::new(), cx));
            return;
        }
        let (rows, complete) = self.loaded_section(section);
        if complete {
            let truncated = rows.len() > SELECT_ALL_LIMIT;
            let threads: Vec<ThreadSummary> = rows
                .filter_map(|ix| self.row(ix).cloned())
                .take(SELECT_ALL_LIMIT)
                .collect();
            self.apply_day_action(section.group, threads, truncated, action, window, cx);
            return;
        }
        let (source, query, now) = (self.source.clone(), self.query.clone(), self.now);
        self.day_task = cx.spawn_in(window, async move |this, cx| {
            let read_query = query.clone();
            let read = cx
                .background_spawn(async move {
                    read_section(source.as_ref(), &read_query, section, now, SELECT_ALL_LIMIT)
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                // Another view: its rows are not this section's.
                if this.query != query || this.aux.is_some() {
                    return;
                }
                match read {
                    Ok((threads, truncated)) => {
                        this.apply_day_action(section.group, threads, truncated, action, window, cx)
                    }
                    Err(error) => {
                        toast::show(
                            Toast::error(format!(
                                "Could not read {}: {error}",
                                section.group.label()
                            )),
                            cx,
                        );
                    }
                }
            })
            .ok();
        });
    }

    /// `threads` are the section's conversations: do `action` to them.
    fn apply_day_action(
        &mut self,
        group: DayGroup,
        threads: Vec<ThreadSummary>,
        truncated: bool,
        action: DayAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if threads.is_empty() {
            return;
        }
        if truncated {
            toast::show(
                Toast::new(format!(
                    "Only the first {} of {}",
                    format::count_noun(threads.len() as u64, "conversation", "conversations"),
                    group.label()
                )),
                cx,
            );
        }
        let all_starred = threads.iter().all(|thread| thread.starred);
        let keys: Vec<ThreadKey> = threads.into_iter().map(|thread| thread.key).collect();
        let change = match action {
            DayAction::Archive => Some(MailAction::Archive { threads: keys }),
            DayAction::Trash => Some(MailAction::Trash { threads: keys }),
            DayAction::MarkRead => Some(MailAction::SetRead {
                threads: keys,
                read: true,
            }),
            DayAction::MarkUnread => Some(MailAction::SetRead {
                threads: keys,
                read: false,
            }),
            DayAction::ToggleStar => Some(MailAction::SetStarred {
                threads: keys,
                starred: !all_starred,
            }),
            DayAction::Select | DayAction::Snooze | DayAction::Label | DayAction::MoveTo => {
                let count = keys.len() as u64;
                self.range = None;
                self.day_selection = Some((group, keys.clone()));
                self.mailbox
                    .update(cx, |mailbox, cx| mailbox.set_selection(keys, cx));
                if action == DayAction::Select {
                    a11y::announce(
                        format!(
                            "Checked {} of {}",
                            format::count_noun(count, "conversation", "conversations"),
                            group.label()
                        ),
                        cx,
                    );
                }
                None
            }
        };
        match (change, action) {
            (Some(change), _) => self
                .mailbox
                .update(cx, |mailbox, cx| mailbox.dispatch(change, cx)),
            (None, DayAction::Snooze) => self.snooze(&Snooze, window, cx),
            (None, DayAction::Label) => self.open_label_picker(PickerKind::Label, window, cx),
            (None, DayAction::MoveTo) => self.open_label_picker(PickerKind::Move, window, cx),
            (None, _) => {}
        }
        cx.notify();
    }

    /// The palette's "Select day": check the conversations of the cursor's
    /// section.
    pub(super) fn select_day(
        &mut self,
        _: &SelectDay,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.cursor_section() {
            Some(section) => self.act_on_section(section, DayAction::Select, window, cx),
            None if self.aux.is_none() => {
                toast::show(Toast::new("Select a conversation first"), cx);
            }
            None => {}
        }
    }

    /// The items of a header's menu.
    fn header_menu_items(
        &self,
        spot: HeaderSpot,
        state: SectionState,
        cx: &mut Context<Self>,
    ) -> Vec<Option<MenuItem>> {
        let list = cx.weak_entity();
        let item = |label: &str, icon: IconName, action: DayAction| {
            let list = list.clone();
            Some(
                MenuItem::new(label.to_owned())
                    .icon(icon)
                    .on_select(move |window, cx| {
                        list.update(cx, |list, cx| list.act_on_header(spot, action, window, cx))
                            .ok();
                    }),
            )
        };
        vec![
            item("Select Conversations", IconName::Check, DayAction::Select),
            None,
            item("Archive", IconName::Archive, DayAction::Archive),
            item("Move to Trash", IconName::Trash, DayAction::Trash),
            item("Snooze…", IconName::Clock, DayAction::Snooze),
            None,
            item("Label…", IconName::Tag, DayAction::Label),
            item("Move to…", IconName::MoveTo, DayAction::MoveTo),
            None,
            item("Mark as Read", IconName::MailOpen, DayAction::MarkRead),
            item("Mark as Unread", IconName::Mail, DayAction::MarkUnread),
            item(
                if state.all_starred { "Unstar" } else { "Star" },
                IconName::Star,
                DayAction::ToggleStar,
            ),
        ]
    }

    /// Open a header's menu at `position` (a right click, or its "…").
    pub fn open_header_menu(
        &mut self,
        spot: HeaderSpot,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(section) = self.header_section(spot, cx) else {
            return;
        };
        if self.aux.is_some() {
            return;
        }
        window.focus(&self.focus_handle, cx);
        let title = self.day_label(section.group);
        let items = self.header_menu_items(spot, self.section_state(section), cx);
        let menu = ContextMenu::build(position, window, cx, move |menu| {
            items
                .into_iter()
                .fold(menu.header(title), |menu, item| match item {
                    Some(item) => menu.item(item),
                    None => menu.separator(),
                })
        });
        let subscription = cx.subscribe(&menu, |this, _, _: &DismissEvent, cx| {
            this.row_menu = None;
            this.header_menu = None;
            cx.notify();
        });
        self.row_menu = Some((menu, subscription));
        self.header_menu = Some(spot);
        cx.notify();
    }

    /// A day section's header: drawn above the section's first row, or
    /// stuck at the top of the list. Quiet: small semibold muted text
    /// sitting on the row below, in line with the rows' pictures and unread
    /// dots, with the section's buttons on the right while the pointer is
    /// over it. The sticky copy is opaque, takes the clicks it covers, and is
    /// not a second heading for assistive technology.
    pub(super) fn render_day_header(
        &mut self,
        spot: HeaderSpot,
        group: DayGroup,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let label = self.day_label(group);
        let theme = Theme::get(cx);
        let (surface, border, muted) = (theme.surface, theme.border, theme.text_muted);
        let selected = self.day_selected(group, cx);
        let shown = selected || self.hovered_header == Some(spot) || self.header_menu == Some(spot);
        let section = match spot {
            HeaderSpot::Row(anchor) => Some(DaySection { anchor, group }),
            HeaderSpot::Sticky => self.sticky_section,
        };
        let actions = section
            .filter(|_| shown)
            .map(|section| self.render_header_actions(spot, section, &label, selected, cx));
        let header = match spot {
            HeaderSpot::Sticky => div()
                .id("day-header-sticky")
                .debug_selector(|| "day-header-sticky".to_owned())
                .occlude()
                .bg(surface),
            HeaderSpot::Row(ix) => div()
                .a11y_heading(("day-header", ix), 2, label.clone())
                .debug_selector(move || format!("day-header-{ix}")),
        };
        header
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                this.on_header_hover(spot, *hovered, cx);
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.open_header_menu(spot, event.position, window, cx);
                }),
            )
            .h(DAY_HEADER_HEIGHT)
            .w_full()
            .flex_none()
            .flex()
            .items_end()
            .gap(space::S2)
            .pb(space::S1_5)
            // The marker and the unread gutter: where pictures start.
            .pl(px(25.))
            .pr(space::S3)
            .border_b_1()
            .border_color(border)
            .text_size(text::SM)
            .line_height(px(16.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(muted)
            .child(div().flex_1().min_w_0().truncate().child(label))
            .children(actions)
            .into_any_element()
    }

    /// The buttons on the right of a header: check, read / unread, archive,
    /// more. As tall as the label's line, so the 22 pt buttons centre on it
    /// and the header keeps its height.
    fn render_header_actions(
        &self,
        spot: HeaderSpot,
        section: DaySection,
        label: &SharedString,
        selected: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let state = self.section_state(section);
        let suffix = spot.suffix();
        let button = |name: &'static str,
                      icon: IconName,
                      tip: &'static str,
                      spoken: String,
                      action: Option<DayAction>,
                      on: bool,
                      cx: &mut Context<Self>| {
            let selector = format!("{name}-{suffix}");
            div()
                .flex_none()
                .debug_selector(move || selector.clone())
                .child(
                    IconButton::new(name, icon)
                        .small()
                        .selected(on)
                        .tooltip(tip, None)
                        .label(spoken)
                        .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            match action {
                                Some(action) => this.act_on_header(spot, action, window, cx),
                                None => this.open_header_menu(spot, event.position(), window, cx),
                            }
                        })),
                )
        };
        let (read_tip, read_spoken, read_icon, read_action) = if state.any_unread {
            (
                "Mark all as read",
                format!("Mark all of {label} as read"),
                IconName::MailOpen,
                DayAction::MarkRead,
            )
        } else {
            (
                "Mark all as unread",
                format!("Mark all of {label} as unread"),
                IconName::Mail,
                DayAction::MarkUnread,
            )
        };
        let (select_tip, select_spoken) = if selected {
            (
                "Uncheck all",
                format!("Uncheck the conversations of {label}"),
            )
        } else {
            ("Select all", format!("Select the conversations of {label}"))
        };
        div()
            .id("day-actions")
            .flex()
            .flex_none()
            .items_center()
            .justify_end()
            .h(px(16.))
            .gap(px(2.))
            .child(button(
                "day-select",
                IconName::Check,
                select_tip,
                select_spoken,
                Some(DayAction::Select),
                selected,
                cx,
            ))
            .child(button(
                "day-read",
                read_icon,
                read_tip,
                read_spoken,
                Some(read_action),
                false,
                cx,
            ))
            .child(button(
                "day-archive",
                IconName::Archive,
                "Archive all",
                format!("Archive all of {label}"),
                Some(DayAction::Archive),
                false,
                cx,
            ))
            .child(button(
                "day-more",
                IconName::More,
                "More actions",
                format!("More actions for {label}"),
                None,
                false,
                cx,
            ))
            .into_any_element()
    }
}

/// Every conversation of `section` in the view, read from the store: the
/// rows around its anchor, page by page outwards, until a row of another
/// section on each side (rows are filed with the clock `now`, the one the
/// list draws with). At most `limit`, newest first; the flag says whether
/// there were more.
pub fn read_section(
    source: &dyn ThreadSource,
    query: &ThreadQuery,
    section: DaySection,
    now: Timestamp,
    limit: usize,
) -> rumomail_core::Result<(Vec<ThreadSummary>, bool)> {
    let in_section =
        |thread: &ThreadSummary| DayGroup::of(thread.sort_date(), now) == Some(section.group);
    let step = PageRequest::MAX_PAGE_SIZE as usize;
    // Upwards from the row above the anchor (newer rows come first).
    let mut above: Vec<ThreadSummary> = Vec::new();
    let mut start = section.anchor;
    'up: while start > 0 && above.len() <= limit {
        let from = start.saturating_sub(step);
        let page = source.page(
            query,
            &PageRequest::offset(from as u64, (start - from) as u32),
        )?;
        if page.threads.is_empty() {
            break;
        }
        for thread in page.threads.into_iter().rev() {
            if !in_section(&thread) {
                break 'up;
            }
            above.push(thread);
        }
        start = from;
    }
    above.reverse();
    // Downwards from the anchor.
    let mut threads = above;
    let mut at = section.anchor;
    'down: while threads.len() <= limit {
        let page = source.page(query, &PageRequest::offset(at as u64, step as u32))?;
        let count = page.threads.len();
        for thread in page.threads {
            if !in_section(&thread) {
                break 'down;
            }
            threads.push(thread);
        }
        if count < step {
            break;
        }
        at += count;
    }
    let truncated = threads.len() > limit;
    threads.truncate(limit);
    Ok((threads, truncated))
}
