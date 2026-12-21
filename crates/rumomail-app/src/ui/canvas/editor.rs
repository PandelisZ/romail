//! Edit mode: one block's text in the app's text field.
//!
//! The field lives in the block's row inside the list (never inside the
//! `MailNav` navigation element), so letters are text. The row's wrapper
//! intercepts a few of the field's own actions in the capture phase to make
//! it feel like a block editor:
//!
//! | Key | In a text block |
//! |---|---|
//! | `enter` | split here; a list item continues the list, an empty one leaves it |
//! | `shift-enter` | a line break inside the block |
//! | `backspace` at the start | heading / list / quote → text; empty → delete; text → join the block above |
//! | `up` / `down` on the first / last line | edit the block above / below |
//! | `tab` / `shift-tab` (`cmd-]` / `cmd-[`) | indent / outdent a list item |
//! | `cmd-shift-8` / `7` / `9` | bulleted list / numbered list / quote |
//! | `escape` | back to navigation |
//!
//! Typing `/` into an empty block opens the slash menu; typing a markdown
//! prefix (`# `, `- `, `1. `, `[] `, `> `, `! `, `` ``` ``, `---`) at the
//! start of a paragraph converts it. Code blocks take `enter` as a newline;
//! an ask block sends its prompt on `enter`.

use super::model::{self, Shortcut};
use super::{CanvasView, inline};
use crate::ui::text_input::{self as ti, TextInput, TextInputEvent};
use gpui::{
    AnyElement, Bounds, Context, Entity, Focusable as _, Pixels, Subscription, Window, canvas, div,
    prelude::*,
};
use rumomail_canvas::CanvasOp;
use rumomail_canvas::blocks::{Block, InlineLink, Span};
use rumomail_canvas::doc::{BlockId, Position};
use std::cell::Cell;
use std::rc::Rc;

/// What kind of field a block is edited in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FieldKind {
    /// Rich text (marks shown while typing).
    Text,
    /// Plain, monospaced; `enter` is a newline.
    Code,
    /// The agent prompt; `enter` sends it.
    Ask,
}

/// Where the caret goes when an edit starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Caret {
    Start,
    End,
    At(usize),
}

pub(super) struct Editing {
    pub id: BlockId,
    pub input: Entity<TextInput>,
    /// Internal links parked in the field (see `inline`).
    refs: Vec<InlineLink>,
    /// The block as it is now (kind changes apply at once; the text is
    /// read back from the field on commit).
    pub block: Block,
    pub field: FieldKind,
    /// Window bounds of the field's row, for the first/last-line test.
    pub bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    _subscriptions: Vec<Subscription>,
}

impl Editing {
    /// The block with the field's current text.
    fn current(&self, cx: &gpui::App) -> Block {
        let input = self.input.read(cx);
        match (&self.block, self.field) {
            (Block::Code { language, .. }, _) => Block::Code {
                language: language.clone(),
                text: input.text().to_owned(),
            },
            (Block::Ask { run, .. }, _) => Block::Ask {
                prompt: input.text().trim().to_owned(),
                run: run.clone(),
            },
            (block, _) => {
                let spans = inline::from_rich(&input.document(), &self.refs);
                model::with_inline(block, model::apply_inline_markdown(spans))
            }
        }
    }
}

/// Split spans at a byte offset of their joined text.
pub(super) fn split_spans(spans: &[Span], at: usize) -> (Vec<Span>, Vec<Span>) {
    let mut left = Vec::new();
    let mut right = Vec::new();
    let mut offset = 0;
    for span in spans {
        let end = offset + span.text.len();
        if end <= at {
            left.push(span.clone());
        } else if offset >= at {
            right.push(span.clone());
        } else {
            let mut cut = at - offset;
            while !span.text.is_char_boundary(cut) {
                cut -= 1;
            }
            left.push(Span {
                text: span.text[..cut].to_owned(),
                ..span.clone()
            });
            right.push(Span {
                text: span.text[cut..].to_owned(),
                ..span.clone()
            });
        }
        offset = end;
    }
    (model::merge_spans(left), model::merge_spans(right))
}

fn placeholder(block: &Block) -> &'static str {
    match block {
        Block::Heading { level: 1, .. } => "Heading",
        Block::Heading { .. } => "Subheading",
        Block::Bullet { .. } | Block::Numbered { .. } => "List item",
        Block::Todo { .. } => "To-do",
        Block::Quote { .. } => "Quote",
        Block::Callout { .. } => "A note to stand out",
        Block::Code { .. } => "Code",
        Block::Ask { .. } => "Ask about your mail… ↵ to send, esc to cancel",
        _ => "Write, or type / for blocks and the agent",
    }
}

impl CanvasView {
    /// Start editing on the next frame (the field needs a window), once the
    /// document holds the block.
    pub(super) fn edit_soon(&mut self, id: BlockId, caret: Caret, cx: &mut Context<Self>) {
        self.pending_edit = Some((id, caret));
        cx.notify();
    }

    /// Called from `render`: start a pending edit if its block is there.
    pub(super) fn start_pending_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((id, caret)) = self.pending_edit.take() else {
            return;
        };
        match self.doc.as_ref().and_then(|d| d.index_of(&id)) {
            Some(ix) => {
                cx.defer_in(window, move |this, window, cx| {
                    this.begin_edit_at(ix, caret, window, cx);
                });
            }
            None if self.doc.is_some() => {}
            None => self.pending_edit = Some((id, caret)),
        }
    }

    pub(super) fn begin_edit(
        &mut self,
        ix: usize,
        at_end: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let caret = if at_end { Caret::End } else { Caret::Start };
        self.begin_edit_at(ix, caret, window, cx);
    }

    pub(super) fn begin_edit_at(
        &mut self,
        ix: usize,
        caret: Caret,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(node) = self.doc.as_ref().and_then(|d| d.blocks.get(ix)).cloned() else {
            return;
        };
        if self.editing.as_ref().is_some_and(|e| e.id == node.id) {
            if let Some(editing) = &self.editing {
                {
                    let handle = editing.input.focus_handle(cx);
                    window.focus(&handle, cx)
                };
            }
            return;
        }
        self.commit_edit(cx);
        let editable =
            model::is_text_block(&node.block) || matches!(node.block, Block::Ask { run: None, .. });
        if !editable {
            return;
        }
        let field = match &node.block {
            Block::Code { .. } => FieldKind::Code,
            Block::Ask { .. } => FieldKind::Ask,
            _ => FieldKind::Text,
        };
        let mut refs = Vec::new();
        let placeholder = placeholder(&node.block);
        let input = match &node.block {
            Block::Code { text, .. } => cx.new(|cx| {
                TextInput::multi_line(window, cx)
                    .with_text(text.clone())
                    .placeholder(placeholder)
                    .labelled("Code block")
            }),
            Block::Ask { prompt, .. } => cx.new(|cx| {
                TextInput::multi_line(window, cx)
                    .with_text(prompt.clone())
                    .placeholder(placeholder)
                    .labelled("Ask the canvas agent")
            }),
            block => {
                let spans = model::block_inline(block).unwrap_or_default();
                let (document, parked) = inline::to_rich(spans);
                refs = parked;
                cx.new(|cx| {
                    let mut input = TextInput::multi_line(window, cx)
                        .rich_text()
                        .placeholder(placeholder)
                        .labelled("Block text");
                    input.load_document(&document, cx);
                    input
                })
            }
        };
        input.update(cx, |input, cx| {
            let len = input.text().len();
            let at = match caret {
                Caret::Start => 0,
                Caret::End => len,
                Caret::At(at) => at.min(len),
            };
            let mut at = at;
            while !input.text().is_char_boundary(at) {
                at -= 1;
            }
            input.set_selection(at..at, cx);
        });
        let subscriptions = vec![cx.subscribe_in(
            &input,
            window,
            |this, _, event: &TextInputEvent, window, cx| match event {
                TextInputEvent::Changed => this.on_editor_changed(window, cx),
                TextInputEvent::Blurred => {
                    // Clicking elsewhere ends the edit; the slash menu
                    // taking the keyboard does not.
                    if this.menu.is_none() {
                        cx.defer_in(window, |this, window, cx| {
                            let still_here = this
                                .editing
                                .as_ref()
                                .is_some_and(|e| !e.input.focus_handle(cx).is_focused(window));
                            if still_here && this.menu.is_none() {
                                this.commit_edit(cx);
                                cx.notify();
                            }
                        });
                    }
                }
                _ => {}
            },
        )];
        {
            let handle = input.focus_handle(cx);
            window.focus(&handle, cx)
        };
        self.cursor = ix;
        self.selection = None;
        self.editing = Some(Editing {
            id: node.id,
            input,
            refs,
            block: node.block,
            field,
            bounds: Rc::new(Cell::new(None)),
            _subscriptions: subscriptions,
        });
        self.list.scroll_to_reveal_item(ix);
        cx.notify();
    }

    /// Write the field back into the document (if it changed). The edit
    /// ends; the keyboard is not moved.
    pub(super) fn commit_edit(&mut self, cx: &mut Context<Self>) {
        let Some(editing) = self.editing.take() else {
            return;
        };
        let block = editing.current(cx);
        let Some(node) = self.doc.as_ref().and_then(|d| d.block(&editing.id)) else {
            return;
        };
        if node.block != block {
            let id = editing.id.clone();
            self.apply_user(
                vec![CanvasOp::Replace {
                    id,
                    block: Box::new(block),
                }],
                true,
                cx,
            );
        }
    }

    /// `escape` in a field: commit and go back to navigation. An empty ask
    /// that was never sent goes away.
    pub(super) fn end_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(editing) = &self.editing
            && editing.field == FieldKind::Ask
            && editing.input.read(cx).text().trim().is_empty()
        {
            let id = editing.id.clone();
            self.editing = None;
            self.apply_user(vec![CanvasOp::Remove { id }], false, cx);
        } else {
            self.commit_edit(cx);
        }
        self.focus_nav(window, cx);
        cx.notify();
    }

    /// Change the edited block's kind, keeping its text.
    pub(super) fn convert_editing(&mut self, template: Block, cx: &mut Context<Self>) {
        let Some(editing) = &self.editing else {
            return;
        };
        // The field's text, not the text the edit started with.
        let current = editing.current(cx);
        let spans = model::block_inline(&current)
            .map(<[Span]>::to_vec)
            .unwrap_or_default();
        let Some(editing) = &mut self.editing else {
            return;
        };
        editing.block = model::with_inline(&template, spans);
        if matches!(editing.block, Block::Code { .. }) {
            editing.field = FieldKind::Code;
        }
        let id = editing.id.clone();
        let block = editing.block.clone();
        self.apply_user(
            vec![CanvasOp::Replace {
                id,
                block: Box::new(block),
            }],
            true,
            cx,
        );
    }

    fn on_editor_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editing) = &self.editing else {
            return;
        };
        if editing.field != FieldKind::Text {
            return;
        }
        let text = editing.input.read(cx).text().to_owned();
        // `/` in an empty block: the slash menu turns this block into
        // what is picked.
        if text == "/" {
            editing.input.update(cx, |input, cx| input.clear(cx));
            self.open_menu(super::menu::MenuMode::Convert, window, cx);
            return;
        }
        if !matches!(editing.block, Block::Paragraph { .. }) {
            return;
        }
        match model::typing_shortcut(&text) {
            Some(Shortcut::Convert { block, strip }) => {
                editing
                    .input
                    .update(cx, |input, cx| input.replace_range(0..strip, "", cx));
                let code = matches!(*block, Block::Code { .. });
                self.convert_editing(*block, cx);
                if code {
                    // Code is edited in a plain field: start over in one.
                    let id = self.editing.as_ref().map(|e| e.id.clone());
                    self.commit_edit(cx);
                    if let Some(id) = id {
                        self.edit_soon(id, Caret::End, cx);
                    }
                }
            }
            Some(Shortcut::Divider) => {
                let id = editing.id.clone();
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
            None => {}
        }
    }

    // ---- intercepted field actions ----

    fn editor_enter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editing) = &self.editing else {
            return;
        };
        let id = editing.id.clone();
        if editing.field == FieldKind::Ask {
            let prompt = editing.input.read(cx).text().to_owned();
            self.editing = None;
            self.submit_ask(id, prompt, cx);
            self.focus_nav(window, cx);
            return;
        }
        let current = editing.current(cx);
        let spans = model::block_inline(&current)
            .map(<[Span]>::to_vec)
            .unwrap_or_default();
        let empty = spans.iter().all(|s| s.text.trim().is_empty());
        // An empty list item leaves the list (outdent first).
        if empty && model::is_list_block(&current) {
            let template =
                model::shift_depth(&current, -1).unwrap_or(Block::Paragraph { text: Vec::new() });
            self.convert_editing(template, cx);
            return;
        }
        let at = editing.input.read(cx).cursor();
        let (left, right) = split_spans(&spans, at);
        let next_block = match &current {
            Block::Bullet { depth, .. } => Block::Bullet {
                depth: *depth,
                text: right,
            },
            Block::Numbered { depth, .. } => Block::Numbered {
                depth: *depth,
                text: right,
            },
            Block::Todo { depth, .. } => Block::Todo {
                depth: *depth,
                checked: false,
                text: right,
                due: None,
                thread: None,
            },
            _ => Block::Paragraph { text: right },
        };
        let next = BlockId::mint();
        self.editing = None;
        self.apply_user(
            vec![
                CanvasOp::Replace {
                    id: id.clone(),
                    block: Box::new(model::with_inline(&current, left)),
                },
                CanvasOp::Insert {
                    position: Position::After { id },
                    blocks: vec![(Some(next.clone()), next_block)],
                },
            ],
            true,
            cx,
        );
        self.edit_soon(next, Caret::Start, cx);
    }

    fn editor_backspace_at_start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editing) = &self.editing else {
            return;
        };
        let current = editing.current(cx);
        let id = editing.id.clone();
        match &current {
            Block::Paragraph { text } => {
                let Some(ix) = self.doc.as_ref().and_then(|d| d.index_of(&id)) else {
                    return;
                };
                let previous = ix
                    .checked_sub(1)
                    .and_then(|p| self.doc.as_ref()?.blocks.get(p))
                    .cloned();
                let empty = text.iter().all(|s| s.text.is_empty());
                match previous {
                    // Join the block above (when it holds text).
                    Some(prev) if model::block_inline(&prev.block).is_some() => {
                        let mut joined = model::block_inline(&prev.block)
                            .map(<[Span]>::to_vec)
                            .unwrap_or_default();
                        let caret = joined.iter().map(|s| s.text.len()).sum();
                        joined.extend(text.iter().cloned());
                        self.editing = None;
                        self.apply_user(
                            vec![
                                CanvasOp::Replace {
                                    id: prev.id.clone(),
                                    block: Box::new(model::with_inline(
                                        &prev.block,
                                        model::merge_spans(joined),
                                    )),
                                },
                                CanvasOp::Remove { id },
                            ],
                            true,
                            cx,
                        );
                        self.edit_soon(prev.id, Caret::At(caret), cx);
                    }
                    Some(prev) if empty => {
                        self.editing = None;
                        self.apply_user(vec![CanvasOp::Remove { id }], true, cx);
                        self.cursor = ix - 1;
                        let _ = prev;
                        self.focus_nav(window, cx);
                    }
                    None if empty && self.block_count() > 1 => {
                        self.editing = None;
                        self.apply_user(vec![CanvasOp::Remove { id }], true, cx);
                        self.cursor = 0;
                        self.focus_nav(window, cx);
                    }
                    _ => {}
                }
            }
            Block::Code { text, .. } if text.is_empty() => {
                self.editing = None;
                self.apply_user(
                    vec![CanvasOp::Replace {
                        id: id.clone(),
                        block: Box::new(Block::Paragraph { text: Vec::new() }),
                    }],
                    true,
                    cx,
                );
                self.edit_soon(id, Caret::Start, cx);
            }
            Block::Code { .. } | Block::Ask { .. } => {}
            block => {
                // Heading, list, to-do, quote, callout → back to text (a
                // nested item outdents first).
                let template =
                    model::shift_depth(block, -1).unwrap_or(Block::Paragraph { text: Vec::new() });
                self.convert_editing(template, cx);
            }
        }
    }

    /// `up` / `down` past the field's first / last line: edit the next
    /// text block that way (or leave the field for navigation).
    fn editor_leave(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.editing.as_ref().map(|e| e.id.clone()) else {
            return;
        };
        let Some(ix) = self.doc.as_ref().and_then(|d| d.index_of(&id)) else {
            return;
        };
        let target = ix as isize + delta;
        if target < 0 || target as usize >= self.block_count() {
            return;
        }
        let target = target as usize;
        let editable = self
            .doc
            .as_ref()
            .and_then(|d| d.blocks.get(target))
            .is_some_and(|n| model::is_text_block(&n.block));
        if editable {
            let caret = if delta < 0 { Caret::End } else { Caret::Start };
            self.begin_edit_at(target, caret, window, cx);
        } else {
            self.commit_edit(cx);
            self.cursor = target;
            self.focus_nav(window, cx);
            self.list.scroll_to_reveal_item(target);
            cx.notify();
        }
    }

    /// Whether the caret is on the field's first (`up`) or last line.
    fn caret_at_edge(&self, up: bool, cx: &gpui::App) -> bool {
        let Some(editing) = &self.editing else {
            return false;
        };
        let input = editing.input.read(cx);
        let cursor = input.cursor();
        if up && cursor == 0 || !up && cursor == input.text().len() {
            return true;
        }
        let (Some(caret), Some(bounds)) = (input.caret_bounds(), editing.bounds.get()) else {
            return false;
        };
        let line = caret.size.height;
        if up {
            caret.top() < bounds.top() + line * 0.9
        } else {
            caret.bottom() > bounds.bottom() - line * 0.9
        }
    }

    fn editor_indent(&mut self, delta: i8, cx: &mut Context<Self>) {
        let Some(editing) = &self.editing else {
            return;
        };
        let current = editing.current(cx);
        if let Some(shifted) = model::shift_depth(&current, delta) {
            self.convert_editing(shifted, cx);
        }
    }

    fn editor_paste(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(item) = cx.read_from_clipboard() else {
            return false;
        };
        let from_canvas = matches!(
            item.entries().first(),
            Some(gpui::ClipboardEntry::String(s)) if s.metadata.is_some()
        );
        let multi_line = item.text().is_some_and(|t| t.trim_end().contains('\n'));
        if !from_canvas && !multi_line {
            return false;
        }
        let blocks = super::paste_blocks(&item);
        if blocks.is_empty() {
            return false;
        }
        let Some(id) = self.editing.as_ref().map(|e| e.id.clone()) else {
            return false;
        };
        self.commit_edit(cx);
        let ids: Vec<BlockId> = blocks.iter().map(|_| BlockId::mint()).collect();
        let last = ids.last().cloned();
        self.apply_user(
            vec![CanvasOp::Insert {
                position: Position::After { id },
                blocks: ids.into_iter().map(Some).zip(blocks).collect(),
            }],
            true,
            cx,
        );
        if let Some(last) = last
            && let Some(ix) = self.doc.as_ref().and_then(|d| d.index_of(&last))
        {
            self.cursor = ix;
        }
        self.focus_nav(window, cx);
        true
    }

    /// The edited block's field, wired for block editing.
    pub(super) fn render_editor(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let editing = self.editing.as_ref()?;
        let field = editing.field;
        let bounds = editing.bounds.clone();
        let el = div()
            .id("canvas-editor")
            .relative()
            .w_full()
            .min_w_0()
            .child(editing.input.clone())
            .child(
                canvas(move |b, _, _| bounds.set(Some(b)), |_, _, _, _| {})
                    .absolute()
                    .inset_0(),
            )
            .capture_action(cx.listener(move |this, _: &ti::Newline, window, cx| {
                if field == FieldKind::Code || window.modifiers().shift {
                    return;
                }
                cx.stop_propagation();
                this.editor_enter(window, cx);
            }))
            .capture_action(cx.listener(|this, _: &ti::Backspace, window, cx| {
                let at_start = this
                    .editing
                    .as_ref()
                    .is_some_and(|e| e.input.read(cx).selection() == (0..0));
                if at_start {
                    cx.stop_propagation();
                    this.editor_backspace_at_start(window, cx);
                }
            }))
            .capture_action(cx.listener(|this, _: &ti::Up, window, cx| {
                if this.menu.is_none() && this.caret_at_edge(true, cx) {
                    cx.stop_propagation();
                    this.editor_leave(-1, window, cx);
                }
            }))
            .capture_action(cx.listener(|this, _: &ti::Down, window, cx| {
                if this.menu.is_none() && this.caret_at_edge(false, cx) {
                    cx.stop_propagation();
                    this.editor_leave(1, window, cx);
                }
            }))
            .capture_action(cx.listener(|this, _: &ti::FocusNextField, _, cx| {
                cx.stop_propagation();
                this.editor_indent(1, cx);
            }))
            .capture_action(cx.listener(|this, _: &ti::FocusPrevField, _, cx| {
                cx.stop_propagation();
                this.editor_indent(-1, cx);
            }))
            .capture_action(cx.listener(|this, _: &ti::Indent, _, cx| {
                cx.stop_propagation();
                this.editor_indent(1, cx);
            }))
            .capture_action(cx.listener(|this, _: &ti::Outdent, _, cx| {
                cx.stop_propagation();
                this.editor_indent(-1, cx);
            }))
            .capture_action(cx.listener(|this, _: &ti::BulletList, _, cx| {
                cx.stop_propagation();
                this.convert_editing(
                    Block::Bullet {
                        depth: 0,
                        text: Vec::new(),
                    },
                    cx,
                );
            }))
            .capture_action(cx.listener(|this, _: &ti::NumberedList, _, cx| {
                cx.stop_propagation();
                this.convert_editing(
                    Block::Numbered {
                        depth: 0,
                        text: Vec::new(),
                    },
                    cx,
                );
            }))
            .capture_action(cx.listener(|this, _: &ti::BlockQuote, _, cx| {
                cx.stop_propagation();
                this.convert_editing(
                    Block::Quote {
                        text: Vec::new(),
                        cite: None,
                    },
                    cx,
                );
            }))
            .capture_action(cx.listener(|this, _: &ti::Paste, window, cx| {
                if this.editor_paste(window, cx) {
                    cx.stop_propagation();
                }
            }));
        Some(el.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumomail_canvas::blocks::Marks;

    #[test]
    fn spans_split_at_byte_offsets_on_char_boundaries() {
        let spans = vec![
            Span::plain("héllo "),
            Span {
                text: "wörld".into(),
                marks: Marks {
                    bold: true,
                    ..Marks::default()
                },
                link: None,
            },
        ];
        let (l, r) = split_spans(&spans, "héllo wö".len());
        assert_eq!(rumomail_canvas::blocks::inline_text(&l), "héllo wö");
        assert_eq!(rumomail_canvas::blocks::inline_text(&r), "rld");
        assert!(r[0].marks.bold && l[1].marks.bold);
        // Inside a multi-byte char: moved back to the boundary.
        let (l, r) = split_spans(&spans, 2);
        assert_eq!(rumomail_canvas::blocks::inline_text(&l), "h");
        assert_eq!(rumomail_canvas::blocks::inline_text(&r), "éllo wörld");
        let (l, r) = split_spans(&spans, 0);
        assert!(l.is_empty());
        assert_eq!(r.len(), 2);
    }
}
