//! The slash menu ("/") and the conversation picker it leads to.
//!
//! The menu is a glass popover under the block it acts on, with its own
//! query field (outside `MailNav`; its root sets `Modal` so `up` / `down`
//! move the highlight and `escape` closes it). Picking a block kind inserts
//! it after the cursor (navigation mode) or turns the block being edited
//! into it (typed `/` in an empty block). Agent entries become an `ask`
//! block; "Conversation…" switches the menu to a search over the mail cache
//! and embeds the conversation picked as a live card.

use super::model::{self, SlashItem, SlashKind};
use super::{CanvasView, editor::Caret, editor::FieldKind};
use crate::keymap::{self as km, context};
use crate::state::AppState;
use crate::theme::{Theme, radius, space, text};
use crate::ui::components::{Icon, IconName, KeyHint, glass, motion};
use crate::ui::text_input::{TextInput, TextInputEvent};
use gpui::{
    AnchoredPositionMode, AnyElement, Context, Entity, Focusable as _, FontWeight, SharedString,
    Subscription, Task, Window, anchored, deferred, div, point, prelude::*, px,
};
use rumomail_canvas::CanvasOp;
use rumomail_canvas::blocks::{Block, EmbedAction, MailRef, ThreadSnapshot};
use rumomail_canvas::doc::{BlockId, Position};
use rumomail_core::ThreadSummary;
use rumomail_core::query::{AccountScope, MailboxView, PageRequest, ThreadQuery};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum MenuMode {
    /// Insert the picked block after the cursor.
    Insert,
    /// Turn the block being edited into the picked one.
    Convert,
    /// Search for a conversation to embed (after `anchor`, or in place of
    /// the empty block being converted).
    Thread { replace: bool },
}

pub(super) struct Menu {
    pub mode: MenuMode,
    pub input: Entity<TextInput>,
    pub selected: usize,
    /// The block the menu acts on (insert after it / convert it).
    pub anchor: Option<BlockId>,
    pub threads: Vec<ThreadSummary>,
    pub searching: bool,
    /// When it opened: the glass sweeps once and the rim settles.
    opened: std::time::Instant,
    _search: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

/// Rows drawn in the menu.
const MAX_ROWS: usize = 8;

/// The first row shown so that `selected` stays in a window of
/// [`MAX_ROWS`] rows.
fn window_start(selected: usize, len: usize) -> usize {
    if len <= MAX_ROWS {
        return 0;
    }
    selected.saturating_sub(MAX_ROWS - 1).min(len - MAX_ROWS)
}
const MENU_WIDTH: f32 = 340.;

fn slash_icon(kind: SlashKind) -> IconName {
    match kind {
        SlashKind::Ask | SlashKind::Summarise | SlashKind::Brief => IconName::Sparkles,
        SlashKind::Draft => IconName::Compose,
        SlashKind::Text => IconName::File,
        SlashKind::Heading(1) => IconName::Heading1,
        SlashKind::Heading(2) => IconName::Heading2,
        SlashKind::Heading(_) => IconName::Heading3,
        SlashKind::Bullet => IconName::List,
        SlashKind::Numbered => IconName::ListOrdered,
        SlashKind::Todo => IconName::Check,
        SlashKind::Quote => IconName::Quote,
        SlashKind::Code => IconName::Code,
        SlashKind::Callout => IconName::Info,
        SlashKind::Divider => IconName::Dot,
        SlashKind::Thread => IconName::Mail,
    }
}

impl CanvasView {
    pub(super) fn open_menu(
        &mut self,
        mode: MenuMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.doc.is_none() {
            return;
        }
        let anchor = match mode {
            MenuMode::Convert => self.editing.as_ref().map(|e| e.id.clone()),
            _ => self.cursor_block().map(|n| n.id.clone()),
        };
        let placeholder = match mode {
            MenuMode::Thread { .. } => "Search conversations",
            _ => "Filter blocks and agent commands",
        };
        let input = cx.new(|cx| {
            TextInput::single_line(window, cx)
                .placeholder(placeholder)
                .labelled("Insert block")
        });
        let subscriptions = vec![cx.subscribe_in(
            &input,
            window,
            |this, _, event: &TextInputEvent, window, cx| match event {
                TextInputEvent::Changed => this.menu_query_changed(cx),
                TextInputEvent::Submitted => this.pick_selected(window, cx),
                _ => {}
            },
        )];
        // Set before focusing: the editor's blur sees the menu and stays.
        self.menu = Some(Menu {
            mode: mode.clone(),
            input: input.clone(),
            selected: 0,
            anchor,
            threads: Vec::new(),
            searching: false,
            opened: std::time::Instant::now(),
            _search: None,
            _subscriptions: subscriptions,
        });
        {
            let handle = input.focus_handle(cx);
            window.focus(&handle, cx)
        };
        if matches!(mode, MenuMode::Thread { .. }) {
            self.search_threads(String::new(), cx);
        }
        cx.notify();
    }

    pub(super) fn close_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.menu.take() else {
            return;
        };
        let back_to_editor = matches!(
            menu.mode,
            MenuMode::Convert | MenuMode::Thread { replace: true }
        );
        match (&self.editing, back_to_editor) {
            (Some(editing), true) => {
                let handle = editing.input.focus_handle(cx);
                window.focus(&handle, cx)
            }
            _ => self.focus_nav(window, cx),
        }
        cx.notify();
    }

    fn menu_items(&self, cx: &gpui::App) -> Vec<SlashItem> {
        let Some(menu) = &self.menu else {
            return Vec::new();
        };
        let query = menu.input.read(cx).text().to_owned();
        let mut items = model::filter_slash(&query);
        if menu.mode == MenuMode::Convert {
            // Converting an empty block into a picker of itself makes no
            // sense for "Regenerate" only when the doc is a page.
            items.retain(|i| i.kind != SlashKind::Brief || self.day().is_some());
        } else if self.day().is_none() {
            items.retain(|i| i.kind != SlashKind::Brief);
        }
        items
    }

    fn menu_len(&self, cx: &gpui::App) -> usize {
        match &self.menu {
            Some(Menu {
                mode: MenuMode::Thread { .. },
                threads,
                ..
            }) => threads.len(),
            Some(_) => self.menu_items(cx).len(),
            None => 0,
        }
    }

    fn menu_query_changed(&mut self, cx: &mut Context<Self>) {
        let Some(menu) = &mut self.menu else {
            return;
        };
        menu.selected = 0;
        if matches!(menu.mode, MenuMode::Thread { .. }) {
            let query = menu.input.read(cx).text().to_owned();
            self.search_threads(query, cx);
        }
        cx.notify();
    }

    fn search_threads(&mut self, query: String, cx: &mut Context<Self>) {
        let store = AppState::store(cx);
        let scope = self.mailbox.read(cx).scope();
        let Some(menu) = &mut self.menu else {
            return;
        };
        menu.searching = true;
        let query = query.trim().to_owned();
        menu._search = Some(cx.spawn(async move |this, cx| {
            let found = cx
                .background_spawn(async move {
                    let view = if query.is_empty() {
                        MailboxView::inbox()
                    } else {
                        MailboxView::Search(query)
                    };
                    store
                        .list_threads(&ThreadQuery::new(scope, view), &PageRequest::top(20))
                        .or_else(|_| {
                            // Search may need the service; fall back to the
                            // cache's inbox.
                            store.list_threads(
                                &ThreadQuery::inbox(AccountScope::All),
                                &PageRequest::top(20),
                            )
                        })
                })
                .await;
            this.update(cx, |this, cx| {
                if let Some(menu) = &mut this.menu {
                    menu.searching = false;
                    menu.threads = found.map(|page| page.threads).unwrap_or_default();
                    menu.selected = 0;
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    fn menu_step(&mut self, delta: isize, cx: &mut Context<Self>) {
        let len = self.menu_len(cx);
        if let Some(menu) = &mut self.menu
            && len > 0
        {
            menu.selected = (menu.selected as isize + delta).rem_euclid(len as isize) as usize;
            cx.notify();
        }
    }

    fn pick_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = &self.menu else {
            return;
        };
        let selected = menu.selected;
        if matches!(menu.mode, MenuMode::Thread { .. }) {
            if let Some(thread) = menu.threads.get(selected).cloned() {
                self.pick_thread(thread, window, cx);
            }
            return;
        }
        if let Some(item) = self.menu_items(cx).get(selected).copied() {
            self.pick(item.kind, window, cx);
        }
    }

    /// Do what the entry says.
    pub(super) fn pick(&mut self, kind: SlashKind, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.menu.take() else {
            return;
        };
        let converting = menu.mode == MenuMode::Convert;
        let anchor = menu.anchor.clone();
        // The subject of the conversation the agent command is about.
        let context_subject = anchor
            .as_ref()
            .and_then(|id| self.doc.as_ref()?.index_of(id))
            .and_then(|ix| {
                let doc = self.doc.as_ref()?;
                doc.blocks[..=ix].iter().rev().find_map(|n| match &n.block {
                    Block::ThreadEmbed { snapshot, .. } => Some(snapshot.subject.clone()),
                    _ => None,
                })
            });
        if kind == SlashKind::Thread {
            drop(menu);
            self.open_menu(
                MenuMode::Thread {
                    replace: converting,
                },
                window,
                cx,
            );
            if let Some(m) = &mut self.menu {
                m.anchor = anchor;
            }
            return;
        }
        if kind == SlashKind::Brief {
            if converting {
                self.drop_editing_block(cx);
            }
            self.focus_nav(window, cx);
            self.regenerate(cx);
            return;
        }
        if converting {
            let Some(editing) = &self.editing else {
                return;
            };
            let id = editing.id.clone();
            match kind {
                SlashKind::Ask => {
                    self.editing = None;
                    self.apply_user(
                        vec![CanvasOp::Replace {
                            id: id.clone(),
                            block: Box::new(Block::Ask {
                                prompt: String::new(),
                                run: None,
                            }),
                        }],
                        true,
                        cx,
                    );
                    self.edit_soon(id, Caret::End, cx);
                }
                SlashKind::Summarise | SlashKind::Draft => {
                    self.editing = None;
                    let prompt = model::agent_prompt(kind, context_subject.as_deref());
                    self.focus_nav(window, cx);
                    self.submit_ask(id, prompt, cx);
                }
                SlashKind::Divider => {
                    self.editing = None;
                    let next = BlockId::mint();
                    self.apply_user(
                        vec![
                            CanvasOp::Replace {
                                id: id.clone(),
                                block: Box::new(Block::Divider),
                            },
                            CanvasOp::Insert {
                                position: Position::After { id },
                                blocks: vec![(
                                    Some(next.clone()),
                                    Block::Paragraph { text: Vec::new() },
                                )],
                            },
                        ],
                        true,
                        cx,
                    );
                    self.edit_soon(next, Caret::Start, cx);
                }
                kind => {
                    let Some(template) = kind.block() else {
                        return;
                    };
                    let plain = matches!(template, Block::Code { .. });
                    self.convert_editing(template, cx);
                    if plain
                        || self
                            .editing
                            .as_ref()
                            .is_some_and(|e| e.field != FieldKind::Text)
                    {
                        let id = self.editing.as_ref().map(|e| e.id.clone());
                        self.commit_edit(cx);
                        if let Some(id) = id {
                            self.edit_soon(id, Caret::End, cx);
                        }
                    } else if let Some(editing) = &self.editing {
                        {
                            let handle = editing.input.focus_handle(cx);
                            window.focus(&handle, cx)
                        };
                    }
                }
            }
            cx.notify();
            return;
        }
        // Insert after the anchor.
        let position = anchor
            .map(|id| Position::After { id })
            .unwrap_or(Position::End);
        match kind {
            SlashKind::Ask => {
                self.insert_and_edit(
                    position,
                    Block::Ask {
                        prompt: String::new(),
                        run: None,
                    },
                    cx,
                );
            }
            SlashKind::Summarise | SlashKind::Draft => {
                let id = BlockId::mint();
                let prompt = model::agent_prompt(kind, context_subject.as_deref());
                self.apply_user(
                    vec![CanvasOp::Insert {
                        position,
                        blocks: vec![(
                            Some(id.clone()),
                            Block::Ask {
                                prompt: prompt.clone(),
                                run: None,
                            },
                        )],
                    }],
                    false,
                    cx,
                );
                self.focus_nav(window, cx);
                self.submit_ask(id, prompt, cx);
            }
            SlashKind::Divider => {
                let id = BlockId::mint();
                self.apply_user(
                    vec![CanvasOp::Insert {
                        position,
                        blocks: vec![(Some(id.clone()), Block::Divider)],
                    }],
                    true,
                    cx,
                );
                if let Some(ix) = self.doc.as_ref().and_then(|d| d.index_of(&id)) {
                    self.cursor = ix;
                }
                self.focus_nav(window, cx);
            }
            kind => {
                if let Some(block) = kind.block() {
                    self.insert_and_edit(position, block, cx);
                }
            }
        }
        cx.notify();
    }

    fn drop_editing_block(&mut self, cx: &mut Context<Self>) {
        if let Some(editing) = self.editing.take() {
            self.apply_user(vec![CanvasOp::Remove { id: editing.id }], false, cx);
        }
    }

    fn pick_thread(&mut self, thread: ThreadSummary, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.menu.take() else {
            return;
        };
        let account = self
            .mailbox
            .read(cx)
            .account(thread.key.account_id)
            .map(|a| a.email.clone())
            .unwrap_or_default();
        let embed = Block::ThreadEmbed {
            thread: MailRef {
                account,
                account_id: Some(thread.key.account_id),
                thread: thread.key.thread_id.clone(),
                message: None,
            },
            snapshot: ThreadSnapshot {
                subject: thread.subject.clone(),
                people: thread
                    .participants
                    .iter()
                    .rev()
                    .map(|a| a.display().to_owned())
                    .collect(),
                snippet: thread.snippet.chars().take(240).collect(),
                unread: thread.unread,
                last_date: Some(thread.last_date),
            },
            note: Vec::new(),
            actions: vec![EmbedAction::Open, EmbedAction::Reply, EmbedAction::Archive],
        };
        self.live.insert(thread.key.clone(), thread);
        let id = BlockId::mint();
        let replace = matches!(menu.mode, MenuMode::Thread { replace: true });
        let ops = match (replace, &self.editing) {
            (true, Some(editing)) => {
                let old = editing.id.clone();
                self.editing = None;
                vec![
                    CanvasOp::Insert {
                        position: Position::After { id: old.clone() },
                        blocks: vec![(Some(id.clone()), embed)],
                    },
                    CanvasOp::Remove { id: old },
                ]
            }
            _ => vec![CanvasOp::Insert {
                position: menu
                    .anchor
                    .map(|id| Position::After { id })
                    .unwrap_or(Position::End),
                blocks: vec![(Some(id.clone()), embed)],
            }],
        };
        self.apply_user(ops, true, cx);
        if let Some(ix) = self.doc.as_ref().and_then(|d| d.index_of(&id)) {
            self.cursor = ix;
            self.list.scroll_to_reveal_item(ix);
        }
        self.focus_nav(window, cx);
        cx.notify();
    }

    /// The popover, positioned under its block (window coordinates of the
    /// list's last layout).
    pub(super) fn render_menu(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let menu = self.menu.as_ref()?;
        let theme = Theme::get(cx).clone();
        let anchor_ix = menu
            .anchor
            .as_ref()
            .and_then(|id| self.doc.as_ref()?.index_of(id));
        let viewport = window.viewport_size();
        let position = anchor_ix
            .and_then(|ix| self.list.bounds_for_item(ix))
            .map(|b| {
                let column = super::blocks::COLUMN_WIDTH;
                let inset =
                    ((f32::from(b.size.width) - column) / 2.).max(0.) + super::blocks::GUTTER;
                point(b.left() + px(inset), b.bottom() - px(4.))
            })
            .unwrap_or_else(|| point((viewport.width - px(MENU_WIDTH)) / 2., px(140.)));
        let thread_mode = matches!(menu.mode, MenuMode::Thread { .. });
        let rows: Vec<AnyElement> = if thread_mode {
            let now = rumomail_core::Timestamp::now();
            let start = window_start(menu.selected, menu.threads.len());
            menu.threads
                .iter()
                .enumerate()
                .skip(start)
                .take(MAX_ROWS)
                .map(|(ix, t)| {
                    let selected = ix == menu.selected;
                    let who: SharedString = t
                        .participants
                        .last()
                        .map(|a| a.display().to_owned())
                        .unwrap_or_default()
                        .into();
                    let thread = t.clone();
                    div()
                        .id(("canvas-menu-thread", ix))
                        .flex()
                        .items_center()
                        .gap(space::S2)
                        .h(px(44.))
                        .px(space::S2)
                        .rounded(radius::CONTROL)
                        .when(selected, |el| el.bg(theme.selection))
                        .hover(|el| el.bg(theme.surface_hover))
                        .cursor_pointer()
                        .child(crate::ui::components::Avatar::new(who.clone()).size(px(26.)))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .flex()
                                        .gap(space::S2)
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .truncate()
                                                .text_size(text::BASE)
                                                .font_weight(if t.unread {
                                                    FontWeight::SEMIBOLD
                                                } else {
                                                    FontWeight::NORMAL
                                                })
                                                .child(SharedString::from(t.subject.clone())),
                                        )
                                        .child(
                                            div()
                                                .flex_none()
                                                .text_size(text::XS)
                                                .text_color(theme.text_faint)
                                                .child(crate::format::list_date(t.last_date, now)),
                                        ),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(text::SM)
                                        .text_color(theme.text_muted)
                                        .child(who),
                                ),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.pick_thread(thread.clone(), window, cx);
                        }))
                        .into_any_element()
                })
                .collect()
        } else {
            let items = self.menu_items(cx);
            let start = window_start(menu.selected, items.len());
            items
                .into_iter()
                .enumerate()
                .skip(start)
                .take(MAX_ROWS)
                .map(|(ix, item)| {
                    let selected = ix == menu.selected;
                    let agent = item.kind.is_agent();
                    div()
                        .id(("canvas-menu-item", ix))
                        .flex()
                        .items_center()
                        .gap(space::S2)
                        .h(px(40.))
                        .px(space::S2)
                        .rounded(radius::CONTROL)
                        .when(selected, |el| el.bg(theme.selection))
                        .hover(|el| el.bg(theme.surface_hover))
                        .cursor_pointer()
                        .child(
                            div()
                                .flex_none()
                                .size(px(26.))
                                .rounded(radius::SM)
                                .flex()
                                .items_center()
                                .justify_center()
                                .bg(if agent {
                                    theme.accent_subtle
                                } else {
                                    theme.surface_hover
                                })
                                .border_1()
                                .border_color(theme.border_subtle)
                                .child(Icon::new(slash_icon(item.kind)).size(px(14.)).color(
                                    if agent {
                                        theme.accent
                                    } else {
                                        theme.text_muted
                                    },
                                )),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .text_size(text::BASE)
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(item.title),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(text::XS)
                                        .text_color(theme.text_faint)
                                        .child(item.hint),
                                ),
                        )
                        .when(!item.shortcut.is_empty(), |el| {
                            // A key is a key cap; markdown syntax ("##",
                            // "1.", "```") is shown as what you would type.
                            if item.shortcut.chars().all(|c| c.is_ascii_alphabetic()) {
                                el.child(KeyHint::keys(item.shortcut))
                            } else {
                                el.child(
                                    div()
                                        .flex_none()
                                        .font_family(theme.font_mono.clone())
                                        .text_size(text::XS)
                                        .text_color(theme.text_faint)
                                        .child(item.shortcut),
                                )
                            }
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if let Some(menu) = &mut this.menu {
                                menu.selected = ix;
                            }
                            this.pick(item.kind, window, cx);
                        }))
                        .into_any_element()
                })
                .collect()
        };
        let empty = rows.is_empty();
        let title = if thread_mode {
            "Embed a conversation"
        } else {
            "Insert"
        };
        // Opening: the panel fades in, its rim settles and one band of
        // light crosses it (nothing moves under Reduce Motion).
        let prefs = motion::prefs(cx);
        let opened = menu.opened.elapsed().as_secs_f32();
        let appear = if prefs.reduce_motion {
            1.
        } else {
            motion::Easing::EaseOut.apply(opened / 0.18)
        };
        let sweep = (!prefs.reduce_motion && opened < 0.72).then(|| opened / 0.72);
        if appear < 1. || sweep.is_some() {
            window.request_animation_frame();
        }
        let panel = glass::panel(cx)
            .id("canvas-menu")
            .relative()
            .opacity(appear)
            .key_context(context::MODAL)
            .w(px(MENU_WIDTH))
            .p(space::S1_5)
            .overflow_hidden()
            .text_size(text::BASE)
            .line_height(px(18.))
            .flex()
            .flex_col()
            .gap(px(2.))
            .occlude()
            .on_action(cx.listener(|this, _: &km::SelectNext, _, cx| this.menu_step(1, cx)))
            .on_action(cx.listener(|this, _: &km::SelectPrev, _, cx| this.menu_step(-1, cx)))
            .on_action(
                cx.listener(|this, _: &km::Confirm, window, cx| this.pick_selected(window, cx)),
            )
            .on_mouse_down_out(cx.listener(|this, _, window, cx| this.close_menu(window, cx)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(space::S2)
                    .h(px(32.))
                    .px(space::S2)
                    .mb(space::S1)
                    .rounded(radius::CONTROL)
                    .bg(theme.surface_hover)
                    .child(
                        Icon::new(if thread_mode {
                            IconName::Search
                        } else {
                            IconName::Plus
                        })
                        .size(px(14.))
                        .color(theme.text_faint),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(text::BASE)
                            .child(menu.input.clone()),
                    )
                    .child(
                        div()
                            .text_size(text::XS)
                            .text_color(theme.text_faint)
                            .child(title),
                    ),
            )
            .children(rows)
            .when(empty, |el| {
                el.child(
                    div()
                        .px(space::S2)
                        .py(space::S3)
                        .text_size(text::SM)
                        .text_color(theme.text_faint)
                        .child(if menu.searching {
                            "Searching…"
                        } else if thread_mode {
                            "No conversations match"
                        } else {
                            "Nothing matches"
                        }),
                )
            })
            .child(
                div()
                    .mt(space::S1)
                    .pt(space::S1_5)
                    .px(space::S2)
                    .border_t_1()
                    .border_color(theme.border_subtle)
                    .flex()
                    .items_center()
                    .gap(space::S3)
                    .text_size(text::XS)
                    .text_color(theme.text_faint)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(space::S1)
                            .child(KeyHint::keys("up").subtle())
                            .child(KeyHint::keys("down").subtle())
                            .child("move"),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(space::S1)
                            .child(KeyHint::keys("enter").subtle())
                            .child("insert"),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(space::S1)
                            .child(KeyHint::keys("escape").subtle())
                            .child("close"),
                    ),
            )
            .child(
                motion::GlassOverlay::new(&theme, prefs, radius::PANEL)
                    .sweep(sweep)
                    .lift(1. - appear),
            );
        Some(
            deferred(
                anchored()
                    .position_mode(AnchoredPositionMode::Window)
                    .position(position)
                    .snap_to_window_with_margin(px(8.))
                    .child(panel),
            )
            .priority(2)
            .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_menu_window_follows_the_selection() {
        assert_eq!(window_start(0, 3), 0);
        assert_eq!(window_start(5, 20), 0);
        assert_eq!(window_start(MAX_ROWS, 20), 1);
        assert_eq!(window_start(19, 20), 20 - MAX_ROWS);
        assert_eq!(window_start(40, 20), 20 - MAX_ROWS);
    }

    /// Each block type in the "/" menu has a glyph of its own, and none of
    /// them borrows a mail action's glyph (Layers is Move and All Mail,
    /// Reply is reply, Keyboard is the shortcuts sheet).
    #[test]
    fn block_types_have_their_own_glyphs() {
        use super::super::model::SLASH_ITEMS;
        let blocks: Vec<IconName> = SLASH_ITEMS
            .iter()
            .filter(|item| {
                !matches!(
                    item.kind,
                    SlashKind::Ask | SlashKind::Summarise | SlashKind::Brief
                )
            })
            .map(|item| slash_icon(item.kind))
            .collect();
        let distinct: std::collections::HashSet<_> = blocks.iter().collect();
        assert_eq!(distinct.len(), blocks.len(), "{blocks:?}");
        for borrowed in [
            IconName::Layers,
            IconName::Reply,
            IconName::Keyboard,
            IconName::More,
        ] {
            assert!(
                !blocks.contains(&borrowed),
                "{borrowed:?} means something else"
            );
        }
    }
}
