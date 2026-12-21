//! The one text field implementation: single-line and multi-line. Owner: shell.
//!
//! GPUI has no built-in text field. This one is modelled on
//! `gpui/examples/input.rs` at the pinned rev and adds what a mail client
//! needs: multi-line editing with soft wrap, word/line/document motions,
//! mouse selection (drag, double-click word, triple-click all), copy/cut/
//! paste, undo/redo with typing coalescing, IME composition (marked text),
//! masked input for secrets, a placeholder and a blinking caret.
//!
//! ```text
//! // In a view constructor (needs `window` for focus subscriptions):
//! let subject = cx.new(|cx| TextInput::single_line(window, cx).placeholder("Subject"));
//! let body = cx.new(|cx| TextInput::multi_line(window, cx).min_rows(8));
//! cx.subscribe(&subject, |this, _input, event: &TextInputEvent, cx| match event {
//!     TextInputEvent::Changed => this.mark_dirty(cx),
//!     TextInputEvent::Submitted => this.focus_body(cx),
//!     _ => {}
//! }).detach();
//!
//! // In render: with the standard box ...
//! TextField::new(&self.subject).label("Subject")
//! // ... or bare (palette header): the entity is itself an element.
//! div().child(self.query.clone())
//! ```
//!
//! ## Keys
//!
//! Editing keys are actions in the `text_input` namespace bound under the
//! `TextInput` key context ([`bind_keys`]). A focused input adds
//! `TextInput` (and `multiline` when multi-line) to the context stack, so:
//!
//! * no `MailNav` single-letter shortcut can fire while typing (an input must
//!   never be rendered inside a `MailNav` element);
//! * `enter` emits [`TextInputEvent::Submitted`] in a single-line input and
//!   inserts a newline in a multi-line one;
//! * `up`/`down` are only bound in multi-line inputs, so a modal's
//!   `SelectPrev`/`SelectNext` still work while its query field has focus;
//! * `escape`, `cmd-k`, `cmd-enter` and the other global bindings bubble to
//!   the surrounding view as usual.
//!
//! ## Text model
//!
//! Content is a `String`; offsets are UTF-8 byte offsets on grapheme
//! boundaries. The platform input handler speaks UTF-16, converted at the
//! boundary. Single-line inputs never contain `\n` (pasted newlines become
//! spaces).
//!
//! ## Rich text
//!
//! A multi-line input built with [`TextInput::rich_text`] is the composer's
//! formatted editor. The text stays one flat `String`; character formatting
//! and the kind of every hard line (paragraph, list item, quote) live next to
//! it ([`rich`]) and follow every edit, including IME composition, paste and
//! undo/redo, because all of them go through one function
//! (`splice_content`). [`TextInput::document`] is the
//! `rumomail_core::RichText` contract; `cmd-b` / `cmd-i` / `cmd-u` and the
//! other formatting keys are bound under `TextInput && rich`
//! ([`rich_key_bindings`]). Nothing is ever parsed as HTML: a paste brings
//! plain text (list and quote markers at line starts become structure) or
//! the formatting of text copied from another rich input.

pub mod rich;

use crate::theme::{Theme, radius, space, text as text_size};
use gpui::{
    AnyElement, App, Bounds, ClipboardEntry, ClipboardItem, ContentMask, Context, CursorStyle,
    Element, ElementId, ElementInputHandler, Entity, EntityInputHandler, EventEmitter, FocusHandle,
    Focusable, FontStyle, FontWeight, GlobalElementId, InspectorElementId, IntoElement, KeyBinding,
    LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, RenderOnce,
    Role, ScrollHandle, SharedString, StrikethroughStyle, Style, Subscription, Task, TextAlign,
    TextRun, UTF16Selection, UnderlineStyle, Window, WrappedLine, actions, div, fill, point,
    prelude::*, px, relative, size,
};
use rich::{Content, Fragment, LineKind, StyleRuns};
use rumomail_core::richtext::{BlockStyle, InlineStyle, RichText};
use std::collections::VecDeque;
use std::ops::Range;
use std::time::{Duration, Instant};
use unicode_segmentation::UnicodeSegmentation;

use super::components::{Icon, IconName};

actions!(
    text_input,
    [
        Backspace,
        Delete,
        Left,
        Right,
        Up,
        Down,
        SelectLeft,
        SelectRight,
        SelectUp,
        SelectDown,
        WordLeft,
        WordRight,
        SelectWordLeft,
        SelectWordRight,
        DeleteWordLeft,
        DeleteWordRight,
        LineStart,
        LineEnd,
        SelectToLineStart,
        SelectToLineEnd,
        DeleteToLineStart,
        DocStart,
        DocEnd,
        SelectToDocStart,
        SelectToDocEnd,
        SelectAll,
        Copy,
        Cut,
        Paste,
        Undo,
        Redo,
        Newline,
        Submit,
        FocusNextField,
        FocusPrevField,
        ShowCharacterPalette,
        /// `cmd-b` in a rich input.
        Bold,
        /// `cmd-i`.
        Italic,
        /// `cmd-u`.
        Underline,
        /// `cmd-shift-x`.
        Strikethrough,
        /// `cmd-e`: inline code.
        InlineCode,
        /// `cmd-shift-8`.
        BulletList,
        /// `cmd-shift-7`.
        NumberedList,
        /// `cmd-shift-9`.
        BlockQuote,
        /// `cmd-]`: nest the list item one level deeper (also `tab`).
        Indent,
        /// `cmd-[`: one level up (also `shift-tab`).
        Outdent,
        /// `cmd-alt-shift-v`: paste the clipboard's text exactly as it is.
        PastePlain,
    ]
);

/// Key context of every input.
pub const CONTEXT: &str = "TextInput";
const MULTILINE: &str = "TextInput && multiline";
const SINGLE_LINE: &str = "TextInput && !multiline";
/// Key context of a rich input whose formatting is switched on.
pub const RICH: &str = "TextInput && rich";

/// Default keys of the formatting commands, in GPUI syntax, for hints.
pub mod format_keys {
    pub const BOLD: &str = "cmd-b";
    pub const ITALIC: &str = "cmd-i";
    pub const UNDERLINE: &str = "cmd-u";
    pub const STRIKETHROUGH: &str = "cmd-shift-x";
    pub const CODE: &str = "cmd-e";
    pub const NUMBERED: &str = "cmd-shift-7";
    pub const BULLETS: &str = "cmd-shift-8";
    pub const QUOTE: &str = "cmd-shift-9";
    pub const INDENT: &str = "cmd-]";
    pub const OUTDENT: &str = "cmd-[";
    pub const PASTE_PLAIN: &str = "cmd-alt-shift-v";
}

/// The formatting keymap of rich inputs (ARCHITECTURE.md section 9, R3).
pub fn rich_key_bindings() -> Vec<KeyBinding> {
    let r = Some(RICH);
    vec![
        KeyBinding::new(format_keys::BOLD, Bold, r),
        KeyBinding::new(format_keys::ITALIC, Italic, r),
        KeyBinding::new(format_keys::UNDERLINE, Underline, r),
        KeyBinding::new(format_keys::STRIKETHROUGH, Strikethrough, r),
        KeyBinding::new(format_keys::CODE, InlineCode, r),
        KeyBinding::new(format_keys::NUMBERED, NumberedList, r),
        KeyBinding::new(format_keys::BULLETS, BulletList, r),
        KeyBinding::new(format_keys::QUOTE, BlockQuote, r),
        KeyBinding::new(format_keys::INDENT, Indent, r),
        KeyBinding::new(format_keys::OUTDENT, Outdent, r),
        KeyBinding::new(format_keys::PASTE_PLAIN, PastePlain, Some(CONTEXT)),
        #[cfg(windows)]
        KeyBinding::new("ctrl-shift-v", PastePlain, Some(CONTEXT)),
    ]
}

/// The editing keymap, as `(keys, context, action)`.
/// Exposed so tests and the help overlay can inspect it.
pub fn key_bindings() -> Vec<KeyBinding> {
    let c = Some(CONTEXT);
    let m = Some(MULTILINE);
    vec![
        KeyBinding::new("backspace", Backspace, c),
        KeyBinding::new("shift-backspace", Backspace, c),
        KeyBinding::new("delete", Delete, c),
        KeyBinding::new("ctrl-d", Delete, c),
        KeyBinding::new("left", Left, c),
        KeyBinding::new("right", Right, c),
        KeyBinding::new("ctrl-b", Left, c),
        KeyBinding::new("ctrl-f", Right, c),
        KeyBinding::new("shift-left", SelectLeft, c),
        KeyBinding::new("shift-right", SelectRight, c),
        KeyBinding::new("alt-left", WordLeft, c),
        KeyBinding::new("alt-right", WordRight, c),
        KeyBinding::new("alt-shift-left", SelectWordLeft, c),
        KeyBinding::new("alt-shift-right", SelectWordRight, c),
        KeyBinding::new("alt-backspace", DeleteWordLeft, c),
        KeyBinding::new("ctrl-w", DeleteWordLeft, c),
        KeyBinding::new("alt-delete", DeleteWordRight, c),
        KeyBinding::new("cmd-left", LineStart, c),
        KeyBinding::new("cmd-right", LineEnd, c),
        KeyBinding::new("home", LineStart, c),
        KeyBinding::new("end", LineEnd, c),
        #[cfg(not(windows))]
        KeyBinding::new("ctrl-a", LineStart, c),
        KeyBinding::new("ctrl-e", LineEnd, c),
        KeyBinding::new("cmd-shift-left", SelectToLineStart, c),
        KeyBinding::new("cmd-shift-right", SelectToLineEnd, c),
        KeyBinding::new("shift-home", SelectToLineStart, c),
        KeyBinding::new("shift-end", SelectToLineEnd, c),
        KeyBinding::new("cmd-backspace", DeleteToLineStart, c),
        KeyBinding::new("cmd-up", DocStart, c),
        KeyBinding::new("cmd-down", DocEnd, c),
        KeyBinding::new("cmd-shift-up", SelectToDocStart, c),
        KeyBinding::new("cmd-shift-down", SelectToDocEnd, c),
        KeyBinding::new("cmd-a", SelectAll, c),
        KeyBinding::new("cmd-c", Copy, c),
        KeyBinding::new("cmd-x", Cut, c),
        KeyBinding::new("cmd-v", Paste, c),
        KeyBinding::new("cmd-z", Undo, c),
        KeyBinding::new("cmd-shift-z", Redo, c),
        #[cfg(windows)]
        KeyBinding::new("ctrl-y", Redo, c),
        #[cfg(not(windows))]
        KeyBinding::new("ctrl-cmd-space", ShowCharacterPalette, c),
        KeyBinding::new("tab", FocusNextField, c),
        KeyBinding::new("shift-tab", FocusPrevField, c),
        KeyBinding::new("enter", Submit, Some(SINGLE_LINE)),
        KeyBinding::new("enter", Newline, m),
        KeyBinding::new("shift-enter", Newline, m),
        KeyBinding::new("up", Up, m),
        KeyBinding::new("down", Down, m),
        #[cfg(not(windows))]
        KeyBinding::new("ctrl-p", Up, m),
        #[cfg(not(windows))]
        KeyBinding::new("ctrl-n", Down, m),
        KeyBinding::new("shift-up", SelectUp, m),
        KeyBinding::new("shift-down", SelectDown, m),
    ]
}

/// Install the editing keymap. Called once from `app::init`.
pub fn bind_keys(cx: &mut App) {
    crate::keymap::bind_local_keys(cx, key_bindings());
    crate::keymap::bind_local_keys(cx, rich_key_bindings());
}

/// Emitted by [`TextInput`]. Subscribe with `cx.subscribe(&input, ..)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextInputEvent {
    /// The text changed (typing, paste, undo, `set_text`).
    Changed,
    /// `enter` in a single-line input.
    Submitted,
    Focused,
    Blurred,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditKind {
    Typing,
    Deleting,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Snapshot {
    content: String,
    selection: Range<usize>,
    /// Formatting of a rich input (and whether it was in plain-text mode),
    /// so undo and redo cross formatting too.
    rich: Option<(StyleRuns, Vec<LineKind>, bool)>,
}

/// The formatting of a rich input. `styles` always covers exactly the bytes
/// of the content and `lines` has one entry per hard line.
struct RichState {
    styles: StyleRuns,
    lines: Vec<LineKind>,
    /// Formatting chosen at an empty selection, for the text typed next.
    pending: Option<rich::Style>,
    /// False in plain-text mode: the document is kept unformatted.
    formatting: bool,
}

/// Indentation of a list level and of a quote.
const LIST_INDENT: Pixels = px(22.);
const QUOTE_INDENT: Pixels = px(14.);

fn indent_of(kind: LineKind) -> Pixels {
    match kind {
        LineKind::Paragraph => px(0.),
        LineKind::Bullet(depth) | LineKind::Numbered(depth) => LIST_INDENT * f32::from(depth),
        LineKind::Quote => QUOTE_INDENT,
    }
}

/// The formatting text inserted at `range` takes: that of what it replaces,
/// otherwise that of the character before it. A link is only continued
/// inside the link, not at its end.
fn insert_style(content: &str, styles: &StyleRuns, range: &Range<usize>) -> rich::Style {
    if !range.is_empty() {
        let mut style = styles.at(range.start);
        if content.as_bytes().get(range.start) == Some(&b'\n') {
            style.link = None;
        }
        return style;
    }
    if range.start == 0 {
        return rich::Style::default();
    }
    let mut style = styles.at(range.start - 1);
    if style.link.is_some() && styles.at(range.start).link != style.link {
        style.link = None;
    }
    style
}

const UNDO_LIMIT: usize = 200;
const COALESCE_WINDOW: Duration = Duration::from_millis(1200);
const BLINK_INTERVAL: Duration = Duration::from_millis(530);
const MASK_CHAR: char = '•';

/// What the last paint laid out; used for hit-testing and vertical motion.
struct LayoutSnapshot {
    lines: Vec<std::rc::Rc<WrappedLine>>,
    /// Display-text byte offset at which each hard line starts.
    starts: Vec<usize>,
    /// Top of each hard line relative to the text origin.
    tops: Vec<Pixels>,
    line_height: Pixels,
    /// Window position of the first line's top-left (includes scroll).
    origin: Point<Pixels>,
    /// Left indentation of each hard line (rich inputs); empty = none.
    indents: Vec<Pixels>,
}

impl LayoutSnapshot {
    fn indent(&self, ix: usize) -> Pixels {
        self.indents.get(ix).copied().unwrap_or(px(0.))
    }

    fn line_for_offset(&self, offset: usize) -> usize {
        self.starts
            .partition_point(|start| *start <= offset)
            .saturating_sub(1)
    }

    /// Caret position for a display offset, relative to the text origin.
    fn position_for_offset(&self, offset: usize) -> Point<Pixels> {
        if self.lines.is_empty() {
            return point(px(0.), px(0.));
        }
        let ix = self.line_for_offset(offset);
        let line = &self.lines[ix];
        let local = offset.saturating_sub(self.starts[ix]).min(line.len());
        let position = line
            .position_for_index(local, self.line_height)
            .unwrap_or_default();
        point(position.x + self.indent(ix), position.y + self.tops[ix])
    }

    /// Display offset closest to a point relative to the text origin.
    fn offset_for_position(&self, position: Point<Pixels>) -> usize {
        if self.lines.is_empty() {
            return 0;
        }
        let ix = self
            .tops
            .partition_point(|top| *top <= position.y)
            .saturating_sub(1);
        let line = &self.lines[ix];
        let local = point(
            (position.x - self.indent(ix)).max(px(0.)),
            position.y - self.tops[ix],
        );
        let index = match line.closest_index_for_position(local, self.line_height) {
            Ok(index) | Err(index) => index,
        };
        self.starts[ix] + index.min(line.len())
    }

    fn height(&self) -> Pixels {
        match (self.tops.last(), self.lines.last()) {
            (Some(top), Some(line)) => *top + line.size(self.line_height).height,
            _ => self.line_height,
        }
    }
}

pub struct TextInput {
    focus_handle: FocusHandle,
    content: String,
    /// Shaped hard lines kept between frames: a keystroke shapes only the
    /// lines it changed (the composer's 2,000-line drafts).
    line_cache: std::rc::Rc<std::cell::RefCell<LineCache>>,
    placeholder: SharedString,
    selected_range: Range<usize>,
    selection_reversed: bool,
    /// IME composition in progress.
    marked_range: Option<Range<usize>>,
    multiline: bool,
    masked: bool,
    disabled: bool,
    min_rows: usize,
    max_height: Option<Pixels>,
    undo_stack: Vec<Snapshot>,
    redo_stack: Vec<Snapshot>,
    last_edit: Option<(EditKind, Instant)>,
    layout: Option<LayoutSnapshot>,
    /// Horizontal scroll of a single-line input.
    scroll_x: Pixels,
    /// Vertical scroll of a multi-line input with `max_height`.
    scroll_handle: ScrollHandle,
    /// The scrolling container the input grows inside (it has no scroll
    /// of its own then): the caret is kept in view by scrolling it.
    scroll_parent: Option<ScrollHandle>,
    /// Remembered column for consecutive up/down moves.
    goal_x: Option<Pixels>,
    reveal_cursor: bool,
    is_selecting: bool,
    cursor_visible: bool,
    blink_task: Option<Task<()>>,
    /// `Some` for a rich input ([`TextInput::rich_text`]).
    rich: Option<RichState>,
    /// What assistive technology calls this field.
    label: SharedString,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<TextInputEvent> for TextInput {}

impl Focusable for TextInput {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

// ---------------------------------------------------------------------------
// Construction and public API
// ---------------------------------------------------------------------------

impl TextInput {
    pub fn single_line(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::new(false, window, cx)
    }

    /// Grows with its content (soft-wrapped). See [`Self::min_rows`] and
    /// [`Self::max_height`].
    pub fn multi_line(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::new(true, window, cx)
    }

    fn new(multiline: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle().tab_stop(true);
        let subscriptions = vec![
            cx.on_focus(&focus_handle, window, |this, _window, cx| {
                this.start_blink(cx);
                cx.emit(TextInputEvent::Focused);
            }),
            cx.on_blur(&focus_handle, window, |this, _window, cx| {
                this.blink_task = None;
                this.cursor_visible = false;
                this.is_selecting = false;
                cx.emit(TextInputEvent::Blurred);
                cx.notify();
            }),
        ];
        Self {
            focus_handle,
            content: String::new(),
            placeholder: SharedString::default(),
            line_cache: Default::default(),
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            multiline,
            masked: false,
            disabled: false,
            min_rows: 1,
            max_height: None,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            last_edit: None,
            layout: None,
            scroll_x: px(0.),
            scroll_handle: ScrollHandle::new(),
            scroll_parent: None,
            goal_x: None,
            reveal_cursor: false,
            is_selecting: false,
            cursor_visible: false,
            blink_task: None,
            rich: None,
            label: SharedString::default(),
            _subscriptions: subscriptions,
        }
    }

    // ---- builders (use inside `cx.new`) ----

    pub fn placeholder(mut self, placeholder: impl Into<SharedString>) -> Self {
        self.placeholder = placeholder.into();
        self
    }
    /// Initial text; the caret is placed at the end. Not an undo step.
    pub fn with_text(mut self, text: impl Into<String>) -> Self {
        self.content = self.sanitize(&text.into());
        self.selected_range = self.content.len()..self.content.len();
        self
    }
    /// Show bullets instead of the text and refuse copy/cut (secrets).
    pub fn masked(mut self) -> Self {
        self.masked = true;
        self
    }
    /// Minimum height of a multi-line input, in lines.
    pub fn min_rows(mut self, rows: usize) -> Self {
        self.min_rows = rows.max(1);
        self
    }
    /// Change [`Self::min_rows`] after construction.
    pub fn set_min_rows(&mut self, rows: usize, cx: &mut Context<Self>) {
        let rows = rows.max(1);
        if self.min_rows != rows {
            self.min_rows = rows;
            cx.notify();
        }
    }
    /// Minimum height of a multi-line input, in lines.
    pub fn min_rows_value(&self) -> usize {
        self.min_rows
    }
    /// A multi-line input taller than this scrolls instead of growing.
    pub fn max_height(mut self, height: Pixels) -> Self {
        self.max_height = Some(height);
        self
    }
    /// A multi-line input that grows inside a scrolling container (tracked
    /// by `handle`) together with other content, such as the composer's
    /// body above the quoted original. Typing and caret motion scroll the
    /// container so the caret stays in view. Use instead of
    /// [`Self::max_height`].
    pub fn scroll_within(mut self, handle: &ScrollHandle) -> Self {
        self.scroll_parent = Some(handle.clone());
        self
    }

    /// A formatted editor (multi-line inputs only): character styles, lists
    /// and quotes, read back with [`Self::document`].
    pub fn rich_text(mut self) -> Self {
        if self.multiline {
            self.rich = Some(RichState {
                styles: StyleRuns::plain(self.content.len()),
                lines: vec![LineKind::Paragraph; self.content.matches('\n').count() + 1],
                pending: None,
                formatting: true,
            });
        }
        self
    }
    /// The name assistive technology announces for this field.
    pub fn labelled(mut self, label: impl Into<SharedString>) -> Self {
        self.label = label.into();
        self
    }

    // ---- reading ----

    pub fn text(&self) -> &str {
        &self.content
    }
    pub fn is_empty(&self) -> bool {
        self.content.is_empty()
    }
    pub fn is_multiline(&self) -> bool {
        self.multiline
    }
    pub fn is_masked(&self) -> bool {
        self.masked
    }
    pub fn is_disabled(&self) -> bool {
        self.disabled
    }
    /// Selection as byte offsets, `start <= end`.
    pub fn selection(&self) -> Range<usize> {
        self.selected_range.clone()
    }
    pub fn selected_text(&self) -> &str {
        &self.content[self.selected_range.clone()]
    }
    /// The moving end of the selection.
    pub fn cursor(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }
    /// Text being composed by the IME, if any.
    pub fn marked_text(&self) -> Option<&str> {
        self.marked_range.clone().map(|range| &self.content[range])
    }
    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }
    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    // ---- writing ----

    /// Replace the whole text (one undo step); the caret goes to the end.
    /// Emits `Changed` if the text differs.
    pub fn set_text(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        let text = self.sanitize(&text.into());
        if text == self.content {
            return;
        }
        self.record_undo(EditKind::Other);
        self.assign_text(&text);
        self.marked_range = None;
        self.set_selection_internal(self.content.len()..self.content.len(), false);
        self.after_edit(cx);
    }

    /// Empty the field and forget its undo history (after a submit).
    pub fn clear(&mut self, cx: &mut Context<Self>) {
        let changed = !self.content.is_empty();
        self.content.clear();
        if let Some(rich) = self.rich.as_mut() {
            rich.styles = StyleRuns::default();
            rich.lines = vec![LineKind::Paragraph];
            rich.pending = None;
        }
        self.marked_range = None;
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.last_edit = None;
        self.set_selection_internal(0..0, false);
        if changed {
            self.after_edit(cx);
        } else {
            cx.notify();
        }
    }

    /// Insert at the caret, replacing the selection (one undo step). This is
    /// what AI "insert draft" and autocomplete acceptance use.
    pub fn insert(&mut self, text: &str, cx: &mut Context<Self>) {
        let range = self.selected_range.clone();
        self.replace(range, text, EditKind::Other, cx);
    }

    /// Replace a byte range (clamped to grapheme boundaries) with `text`.
    pub fn replace_range(&mut self, range: Range<usize>, text: &str, cx: &mut Context<Self>) {
        let range = self.clamp_offset(range.start)..self.clamp_offset(range.end);
        self.replace(range, text, EditKind::Other, cx);
    }

    /// Set the selection (byte offsets, clamped to grapheme boundaries).
    pub fn set_selection(&mut self, range: Range<usize>, cx: &mut Context<Self>) {
        let start = self.clamp_offset(range.start.min(range.end));
        let end = self.clamp_offset(range.start.max(range.end));
        self.set_selection_internal(start..end, false);
        self.after_move(cx);
    }

    pub fn select_all_text(&mut self, cx: &mut Context<Self>) {
        self.set_selection_internal(0..self.content.len(), false);
        self.after_move(cx);
    }

    /// How many hard lines were shaped anew (not taken from the line
    /// cache) since the last call. Tests hold typing to the edited lines.
    pub fn take_lines_shaped(&self) -> usize {
        std::mem::take(&mut self.line_cache.borrow_mut().shaped_last)
    }

    pub fn placeholder_text(&self) -> &str {
        &self.placeholder
    }

    pub fn set_placeholder(
        &mut self,
        placeholder: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.placeholder = placeholder.into();
        cx.notify();
    }

    /// A disabled input shows its text but ignores typing and editing keys.
    pub fn set_disabled(&mut self, disabled: bool, cx: &mut Context<Self>) {
        self.disabled = disabled;
        cx.notify();
    }

    /// Give this input keyboard focus.
    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        window.focus(&self.focus_handle, cx);
    }
}

// ---------------------------------------------------------------------------
// Rich text: formatting commands and the document
// ---------------------------------------------------------------------------

impl TextInput {
    /// Built with [`Self::rich_text`].
    pub fn is_rich(&self) -> bool {
        self.rich.is_some()
    }

    /// Whether formatting commands apply (a rich input outside plain-text
    /// mode).
    pub fn formatting_enabled(&self) -> bool {
        self.rich.as_ref().is_some_and(|rich| rich.formatting)
    }

    /// Switch plain-text mode. Turning formatting off flattens the document
    /// to its plain-text mirror (list numbers, bullets and quote marks
    /// become characters). The switch is an undo step: undoing it brings
    /// the formatting back.
    pub fn set_formatting_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self
            .rich
            .as_ref()
            .is_none_or(|rich| rich.formatting == enabled)
        {
            return;
        }
        self.record_undo(EditKind::Other);
        if !enabled {
            let plain = self.document().to_plain();
            self.content = plain;
            if let Some(rich) = self.rich.as_mut() {
                rich.styles = StyleRuns::plain(self.content.len());
                rich.lines = vec![LineKind::Paragraph; self.content.matches('\n').count() + 1];
                rich.pending = None;
            }
            let end = self.selected_range.end.min(self.content.len());
            let end = self.clamp_offset(end);
            self.marked_range = None;
            self.set_selection_internal(end..end, false);
            cx.emit(TextInputEvent::Changed);
        }
        if let Some(rich) = self.rich.as_mut() {
            rich.formatting = enabled;
        }
        cx.notify();
    }

    /// The document: what a draft stores and what is sent. For an input
    /// that is not rich this is the plain text as a document.
    pub fn document(&self) -> RichText {
        match self.rich.as_ref() {
            Some(rich) => rich::to_document(&self.content, &rich.styles, &rich.lines),
            None => RichText::from_plain(&self.content),
        }
    }

    /// Show `document` (a stored draft). Forgets the undo history; the caret
    /// goes to the start. Emits `Changed` if the text differs.
    pub fn load_document(&mut self, document: &RichText, cx: &mut Context<Self>) {
        let content = rich::from_document(document);
        let changed = content.text != self.content;
        self.content = self.sanitize(&content.text);
        match self.rich.as_mut() {
            // A sanitised text of another length cannot keep its formatting.
            Some(rich) if self.content.len() == content.styles.len() => {
                rich.styles = content.styles;
                rich.lines = content.lines;
                rich.pending = None;
            }
            Some(rich) => {
                rich.styles = StyleRuns::plain(self.content.len());
                rich.lines = vec![LineKind::Paragraph; self.content.matches('\n').count() + 1];
                rich.pending = None;
            }
            None => {}
        }
        self.marked_range = None;
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.last_edit = None;
        self.set_selection_internal(0..0, false);
        if changed {
            self.after_edit(cx);
        } else {
            cx.notify();
        }
    }

    /// Whether `style` is on: for all of the selection, or for the text
    /// that would be typed at the caret.
    pub fn inline_active(&self, style: InlineStyle) -> bool {
        let Some(rich) = self.rich.as_ref().filter(|rich| rich.formatting) else {
            return false;
        };
        if self.selected_range.is_empty() {
            return rich
                .pending
                .clone()
                .unwrap_or_else(|| insert_style(&self.content, &rich.styles, &self.selected_range))
                .has(style);
        }
        let bytes = self.content.as_bytes();
        rich.styles
            .all(self.selected_range.clone(), style, |at| bytes[at] != b'\n')
    }

    /// `cmd-b` and friends: switch `style` for the selection, or for what is
    /// typed next when nothing is selected.
    pub fn toggle_inline(&mut self, style: InlineStyle, cx: &mut Context<Self>) {
        if self.disabled || !self.formatting_enabled() {
            return;
        }
        let on = !self.inline_active(style);
        let range = self.selected_range.clone();
        if range.is_empty() {
            if let Some(rich) = self.rich.as_mut() {
                let mut pending = rich
                    .pending
                    .take()
                    .unwrap_or_else(|| insert_style(&self.content, &rich.styles, &range));
                pending.set(style, on);
                rich.pending = Some(pending);
            }
            self.restart_blink(cx);
            cx.notify();
            return;
        }
        self.record_undo(EditKind::Other);
        if let Some(rich) = self.rich.as_mut() {
            rich.styles.update(range, |run| run.set(style, on));
        }
        self.after_edit(cx);
    }

    /// Indices of the hard lines the selection touches.
    fn selected_lines(&self) -> Range<usize> {
        let first = self.content[..self.selected_range.start]
            .matches('\n')
            .count();
        let last = first
            + self.content[self.selected_range.clone()]
                .matches('\n')
                .count();
        first..last + 1
    }

    /// The kind of the line the caret is in.
    pub fn line_kind(&self) -> LineKind {
        let line = self.content[..self.cursor()].matches('\n').count();
        self.rich
            .as_ref()
            .and_then(|rich| rich.lines.get(line).copied())
            .unwrap_or_default()
    }

    /// The block style of the line the caret is in.
    pub fn block_active(&self) -> BlockStyle {
        self.line_kind().block_style()
    }

    /// Make the selected lines `style`; lines that all have it already go
    /// back to paragraphs (the toolbar buttons toggle).
    pub fn set_block(&mut self, style: BlockStyle, cx: &mut Context<Self>) {
        if self.disabled || !self.formatting_enabled() {
            return;
        }
        let lines = self.selected_lines();
        let Some(rich) = self.rich.as_ref() else {
            return;
        };
        let all = rich.lines[lines.clone()]
            .iter()
            .all(|kind| kind.block_style() == style);
        let target = if all { BlockStyle::Paragraph } else { style };
        let next: Vec<LineKind> = rich.lines[lines.clone()]
            .iter()
            .map(|kind| kind.with_style(target))
            .collect();
        if next == rich.lines[lines.clone()] {
            return;
        }
        self.record_undo(EditKind::Other);
        if let Some(rich) = self.rich.as_mut() {
            rich.lines.splice(lines, next);
        }
        self.after_edit(cx);
    }

    /// Nest the selected list items deeper (`delta` = 1) or bring them up
    /// (-1). False when the selection holds no list item that can move.
    pub fn shift_list_depth(&mut self, delta: i8, cx: &mut Context<Self>) -> bool {
        if self.disabled || !self.formatting_enabled() {
            return false;
        }
        let lines = self.selected_lines();
        let Some(rich) = self.rich.as_ref() else {
            return false;
        };
        if !rich.lines[lines.clone()].iter().any(|kind| kind.is_list()) {
            return false;
        }
        let next: Vec<LineKind> = rich.lines[lines.clone()]
            .iter()
            .map(|kind| kind.shifted(delta).unwrap_or(*kind))
            .collect();
        if next != rich.lines[lines.clone()] {
            self.record_undo(EditKind::Other);
            if let Some(rich) = self.rich.as_mut() {
                rich.lines.splice(lines, next);
            }
            self.after_edit(cx);
        }
        // A list item swallows the key even at its limit.
        true
    }

    /// Take the caret's line one step out of its block: a nested list item
    /// goes up a level, anything else becomes a paragraph. False for a
    /// paragraph.
    fn leave_block(&mut self, cx: &mut Context<Self>) -> bool {
        if self.disabled || !self.formatting_enabled() {
            return false;
        }
        let kind = self.line_kind();
        if kind == LineKind::Paragraph {
            return false;
        }
        let line = self.content[..self.cursor()].matches('\n').count();
        self.record_undo(EditKind::Other);
        if let Some(rich) = self.rich.as_mut() {
            rich.lines[line] = kind.shifted(-1).unwrap_or(LineKind::Paragraph);
        }
        self.after_edit(cx);
        true
    }

    /// Insert formatted content at the selection (one undo step). On an
    /// empty line the content's first line brings its kind along; otherwise
    /// it continues the line it is inserted in.
    pub fn insert_formatted(&mut self, content: Content, cx: &mut Context<Self>) {
        if self.disabled || !self.formatting_enabled() {
            return;
        }
        let range = self.selected_range.clone();
        let on_empty_line =
            range.is_empty() && self.line_start(range.start) == self.line_end(range.start);
        let first = self.content[..range.start].matches('\n').count();
        self.record_undo(EditKind::Other);
        self.splice_content(range.clone(), &content.text);
        if let Some(rich) = self.rich.as_mut() {
            let inserted = range.start..range.start + content.text.len();
            rich.styles.splice_runs(inserted, &content.styles);
            for (offset, kind) in content.lines.iter().enumerate() {
                if offset == 0 && !on_empty_line {
                    continue;
                }
                if let Some(line) = rich.lines.get_mut(first + offset) {
                    *line = *kind;
                }
            }
        }
        let caret = range.start + content.text.len();
        self.marked_range = None;
        self.set_selection_internal(caret..caret, false);
        self.after_edit(cx);
    }

    /// The link at the caret or at the start of the selection: its extent
    /// and target.
    pub fn link_at_selection(&self) -> Option<(Range<usize>, String)> {
        let rich = self.rich.as_ref()?;
        let (range, target) = rich.styles.link_around(self.selected_range.start)?;
        Some((range, target.to_string()))
    }

    /// Set (`Some`) or remove (`None`) the link of the text the link editor
    /// works on: the existing link at the caret, else the selection. With
    /// neither, the target itself is inserted as the linked text. The
    /// target must already be safe (`rich::normalize_link`).
    pub fn apply_link(&mut self, target: Option<&str>, cx: &mut Context<Self>) {
        if self.disabled || !self.formatting_enabled() {
            return;
        }
        let existing = self.link_at_selection().map(|(range, _)| range);
        let range = match (existing, self.selected_range.is_empty()) {
            (Some(range), _) => range,
            (None, false) => self.selected_range.clone(),
            (None, true) => {
                let Some(target) = target else {
                    return;
                };
                let at = self.selected_range.start;
                self.record_undo(EditKind::Other);
                self.splice_content(at..at, target);
                let range = at..at + target.len();
                if let Some(rich) = self.rich.as_mut() {
                    rich.styles
                        .update(range.clone(), |run| run.link = Some(target.into()));
                }
                self.set_selection_internal(range.end..range.end, false);
                self.after_edit(cx);
                return;
            }
        };
        self.record_undo(EditKind::Other);
        if let Some(rich) = self.rich.as_mut() {
            rich.styles
                .update(range.clone(), |run| run.link = target.map(Into::into));
        }
        self.set_selection_internal(range.end..range.end, false);
        self.after_edit(cx);
    }

    /// Where the caret was painted last, in window coordinates (to anchor a
    /// popover at it).
    pub fn caret_bounds(&self) -> Option<Bounds<Pixels>> {
        let layout = self.layout.as_ref()?;
        let position = layout.position_for_offset(self.to_display(self.cursor()));
        Some(Bounds::new(
            point(layout.origin.x + position.x, layout.origin.y + position.y),
            size(px(1.5), layout.line_height),
        ))
    }

    fn bold(&mut self, _: &Bold, _: &mut Window, cx: &mut Context<Self>) {
        self.toggle_inline(InlineStyle::Bold, cx);
    }
    fn italic(&mut self, _: &Italic, _: &mut Window, cx: &mut Context<Self>) {
        self.toggle_inline(InlineStyle::Italic, cx);
    }
    fn underline(&mut self, _: &Underline, _: &mut Window, cx: &mut Context<Self>) {
        self.toggle_inline(InlineStyle::Underline, cx);
    }
    fn strikethrough(&mut self, _: &Strikethrough, _: &mut Window, cx: &mut Context<Self>) {
        self.toggle_inline(InlineStyle::Strikethrough, cx);
    }
    fn inline_code(&mut self, _: &InlineCode, _: &mut Window, cx: &mut Context<Self>) {
        self.toggle_inline(InlineStyle::Code, cx);
    }
    fn bullet_list(&mut self, _: &BulletList, _: &mut Window, cx: &mut Context<Self>) {
        self.set_block(BlockStyle::BulletList, cx);
    }
    fn numbered_list(&mut self, _: &NumberedList, _: &mut Window, cx: &mut Context<Self>) {
        self.set_block(BlockStyle::NumberedList, cx);
    }
    fn block_quote(&mut self, _: &BlockQuote, _: &mut Window, cx: &mut Context<Self>) {
        self.set_block(BlockStyle::Quote, cx);
    }
    fn indent(&mut self, _: &Indent, _: &mut Window, cx: &mut Context<Self>) {
        self.shift_list_depth(1, cx);
    }
    fn outdent(&mut self, _: &Outdent, _: &mut Window, cx: &mut Context<Self>) {
        self.shift_list_depth(-1, cx);
    }
}

// ---------------------------------------------------------------------------
// Editing core
// ---------------------------------------------------------------------------

impl TextInput {
    fn sanitize(&self, text: &str) -> String {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        if self.multiline {
            text
        } else {
            text.replace('\n', " ")
        }
    }

    /// Nearest grapheme boundary at or before `offset`.
    fn clamp_offset(&self, offset: usize) -> usize {
        let offset = offset.min(self.content.len());
        if offset == self.content.len() {
            return offset;
        }
        self.content
            .grapheme_indices(true)
            .map(|(ix, _)| ix)
            .take_while(|ix| *ix <= offset)
            .last()
            .unwrap_or(0)
    }

    fn set_selection_internal(&mut self, range: Range<usize>, reversed: bool) {
        self.selected_range = range;
        self.selection_reversed = reversed && !self.selected_range.is_empty();
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            content: self.content.clone(),
            selection: self.selected_range.clone(),
            rich: self
                .rich
                .as_ref()
                .map(|rich| (rich.styles.clone(), rich.lines.clone(), rich.formatting)),
        }
    }

    /// The one place the text changes: formatting and line kinds of a rich
    /// input follow the edit. Text typed into a line continues that line's
    /// kind (a new list item after `enter`), and takes the formatting chosen
    /// for it or that of its surroundings.
    fn splice_content(&mut self, range: Range<usize>, new_text: &str) {
        if let Some(rich) = self.rich.as_mut() {
            let style = rich
                .pending
                .take()
                .unwrap_or_else(|| insert_style(&self.content, &rich.styles, &range));
            let first = self.content[..range.start].matches('\n').count();
            let removed = self.content[range.clone()].matches('\n').count();
            let added = new_text.matches('\n').count();
            let kind = rich.lines.get(first).copied().unwrap_or_default();
            let from = (first + 1).min(rich.lines.len());
            let to = (first + 1 + removed).min(rich.lines.len());
            rich.lines
                .splice(from..to, std::iter::repeat_n(kind, added));
            rich.styles.splice(range.clone(), new_text.len(), &style);
        }
        self.content.replace_range(range, new_text);
    }

    /// Make the content `text`. A rich input only replaces the part that
    /// differs, so formatting elsewhere survives.
    fn assign_text(&mut self, text: &str) {
        if self.rich.is_none() {
            self.content = text.to_owned();
            return;
        }
        let old = self.content.as_str();
        let mut prefix = old
            .bytes()
            .zip(text.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        while !(old.is_char_boundary(prefix) && text.is_char_boundary(prefix)) {
            prefix -= 1;
        }
        let mut suffix = old[prefix..]
            .bytes()
            .rev()
            .zip(text[prefix..].bytes().rev())
            .take_while(|(a, b)| a == b)
            .count();
        while !(old.is_char_boundary(old.len() - suffix)
            && text.is_char_boundary(text.len() - suffix))
        {
            suffix -= 1;
        }
        let middle = text[prefix..text.len() - suffix].to_owned();
        if let Some(rich) = self.rich.as_mut() {
            rich.pending = None;
        }
        self.splice_content(prefix..old.len() - suffix, &middle);
    }

    fn record_undo(&mut self, kind: EditKind) {
        let now = Instant::now();
        let coalesce = kind != EditKind::Other
            && self
                .last_edit
                .is_some_and(|(last, at)| last == kind && now.duration_since(at) < COALESCE_WINDOW);
        if !coalesce {
            self.undo_stack.push(self.snapshot());
            if self.undo_stack.len() > UNDO_LIMIT {
                self.undo_stack.remove(0);
            }
        }
        self.redo_stack.clear();
        self.last_edit = Some((kind, now));
    }

    /// The single mutation path for user edits.
    fn replace(
        &mut self,
        range: Range<usize>,
        new_text: &str,
        kind: EditKind,
        cx: &mut Context<Self>,
    ) {
        if self.disabled {
            return;
        }
        let new_text = self.sanitize(new_text);
        if range.is_empty() && new_text.is_empty() {
            return;
        }
        self.record_undo(kind);
        // A word boundary ends the typing group, so undo goes word by word.
        if kind == EditKind::Typing && new_text.ends_with(char::is_whitespace) {
            self.last_edit = None;
        }
        self.splice_content(range.clone(), &new_text);
        let caret = range.start + new_text.len();
        self.marked_range = None;
        self.set_selection_internal(caret..caret, false);
        self.after_edit(cx);
    }

    fn after_edit(&mut self, cx: &mut Context<Self>) {
        self.goal_x = None;
        self.reveal_cursor = true;
        self.restart_blink(cx);
        cx.emit(TextInputEvent::Changed);
        cx.notify();
    }

    fn after_move(&mut self, cx: &mut Context<Self>) {
        if let Some(rich) = self.rich.as_mut() {
            rich.pending = None;
        }
        self.last_edit = None;
        self.reveal_cursor = true;
        self.restart_blink(cx);
        cx.notify();
    }

    fn move_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.set_selection_internal(offset..offset, false);
        self.goal_x = None;
        self.after_move(cx);
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        let anchor = if self.selection_reversed {
            self.selected_range.end
        } else {
            self.selected_range.start
        };
        if offset < anchor {
            self.set_selection_internal(offset..anchor, true);
        } else {
            self.set_selection_internal(anchor..offset, false);
        }
        self.after_move(cx);
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .rev()
            .find_map(|(ix, _)| (ix < offset).then_some(ix))
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .find_map(|(ix, _)| (ix > offset).then_some(ix))
            .unwrap_or(self.content.len())
    }

    /// Start of the word before `offset` (skipping whitespace/punctuation).
    fn previous_word_start(&self, offset: usize) -> usize {
        self.content
            .split_word_bound_indices()
            .rev()
            .find(|(ix, word)| *ix < offset && word.chars().any(char::is_alphanumeric))
            .map_or(0, |(ix, _)| ix)
    }

    /// End of the word after `offset`.
    fn next_word_end(&self, offset: usize) -> usize {
        self.content
            .split_word_bound_indices()
            .find(|(ix, word)| ix + word.len() > offset && word.chars().any(char::is_alphanumeric))
            .map_or(self.content.len(), |(ix, word)| ix + word.len())
    }

    fn line_start(&self, offset: usize) -> usize {
        self.content[..offset].rfind('\n').map_or(0, |ix| ix + 1)
    }

    fn line_end(&self, offset: usize) -> usize {
        self.content[offset..]
            .find('\n')
            .map_or(self.content.len(), |ix| offset + ix)
    }

    fn word_range_at(&self, offset: usize) -> Range<usize> {
        self.content
            .split_word_bound_indices()
            .find(|(ix, word)| *ix <= offset && offset < ix + word.len())
            .map_or(offset..offset, |(ix, word)| ix..ix + word.len())
    }

    /// Offset one visual row above/below the caret, using the last layout.
    fn vertical_target(&mut self, direction: f32) -> usize {
        let cursor = self.cursor();
        let display_cursor = self.to_display(cursor);
        let Some(layout) = self.layout.as_ref() else {
            return if direction < 0. {
                0
            } else {
                self.content.len()
            };
        };
        let position = layout.position_for_offset(display_cursor);
        let goal_x = self.goal_x.unwrap_or(position.x);
        let target_y = position.y + layout.line_height * direction + layout.line_height / 2.;
        let target = if target_y < px(0.) {
            0
        } else if target_y >= layout.height() {
            self.content.len()
        } else {
            let display = layout.offset_for_position(point(goal_x, target_y));
            self.content_offset(display)
        };
        self.goal_x = Some(goal_x);
        target
    }

    // ---- masking: content offsets <-> display offsets ----

    fn display_text(&self) -> SharedString {
        if self.masked {
            let mut out = String::with_capacity(self.content.len() * MASK_CHAR.len_utf8());
            out.extend(self.content.chars().map(|_| MASK_CHAR));
            out.into()
        } else {
            SharedString::from(self.content.clone())
        }
    }

    fn to_display(&self, offset: usize) -> usize {
        if self.masked {
            self.content[..offset].chars().count() * MASK_CHAR.len_utf8()
        } else {
            offset
        }
    }

    fn content_offset(&self, display_offset: usize) -> usize {
        if self.masked {
            let chars = display_offset / MASK_CHAR.len_utf8();
            self.content
                .char_indices()
                .nth(chars)
                .map_or(self.content.len(), |(ix, _)| ix)
        } else {
            self.clamp_offset(display_offset)
        }
    }

    // ---- UTF-16 conversion for the platform input handler ----

    fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf8 = 0;
        let mut utf16 = 0;
        for ch in self.content.chars() {
            if utf16 >= offset {
                break;
            }
            utf16 += ch.len_utf16();
            utf8 += ch.len_utf8();
        }
        utf8
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        self.content[..offset.min(self.content.len())]
            .chars()
            .map(char::len_utf16)
            .sum()
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range.start)..self.offset_from_utf16(range.end)
    }

    // ---- caret blink ----

    fn start_blink(&mut self, cx: &mut Context<Self>) {
        self.cursor_visible = true;
        self.blink_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(BLINK_INTERVAL).await;
                let alive = this.update(cx, |this, cx| {
                    this.cursor_visible = !this.cursor_visible;
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
            }
        }));
        cx.notify();
    }

    /// Keep the caret solid while the user is typing or moving.
    fn restart_blink(&mut self, cx: &mut Context<Self>) {
        if self.blink_task.is_some() {
            self.start_blink(cx);
        }
    }
}

// ---------------------------------------------------------------------------
// Action handlers
// ---------------------------------------------------------------------------

impl TextInput {
    fn left(&mut self, _: &Left, _: &mut Window, cx: &mut Context<Self>) {
        let target = if self.selected_range.is_empty() {
            self.previous_boundary(self.cursor())
        } else {
            self.selected_range.start
        };
        self.move_to(target, cx);
    }

    fn right(&mut self, _: &Right, _: &mut Window, cx: &mut Context<Self>) {
        let target = if self.selected_range.is_empty() {
            self.next_boundary(self.cursor())
        } else {
            self.selected_range.end
        };
        self.move_to(target, cx);
    }

    fn up(&mut self, _: &Up, _: &mut Window, cx: &mut Context<Self>) {
        let target = self.vertical_target(-1.);
        let goal = self.goal_x;
        self.move_to(target, cx);
        self.goal_x = goal;
    }

    fn down(&mut self, _: &Down, _: &mut Window, cx: &mut Context<Self>) {
        let target = self.vertical_target(1.);
        let goal = self.goal_x;
        self.move_to(target, cx);
        self.goal_x = goal;
    }

    fn select_left(&mut self, _: &SelectLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor()), cx);
    }

    fn select_right(&mut self, _: &SelectRight, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor()), cx);
    }

    fn select_up(&mut self, _: &SelectUp, _: &mut Window, cx: &mut Context<Self>) {
        let target = self.vertical_target(-1.);
        self.select_to(target, cx);
    }

    fn select_down(&mut self, _: &SelectDown, _: &mut Window, cx: &mut Context<Self>) {
        let target = self.vertical_target(1.);
        self.select_to(target, cx);
    }

    fn word_left(&mut self, _: &WordLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.previous_word_start(self.cursor()), cx);
    }

    fn word_right(&mut self, _: &WordRight, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.next_word_end(self.cursor()), cx);
    }

    fn select_word_left(&mut self, _: &SelectWordLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_word_start(self.cursor()), cx);
    }

    fn select_word_right(&mut self, _: &SelectWordRight, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_word_end(self.cursor()), cx);
    }

    fn line_start_action(&mut self, _: &LineStart, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.line_start(self.cursor()), cx);
    }

    fn line_end_action(&mut self, _: &LineEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.line_end(self.cursor()), cx);
    }

    fn select_to_line_start(
        &mut self,
        _: &SelectToLineStart,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_to(self.line_start(self.cursor()), cx);
    }

    fn select_to_line_end(&mut self, _: &SelectToLineEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.line_end(self.cursor()), cx);
    }

    fn doc_start(&mut self, _: &DocStart, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
    }

    fn doc_end(&mut self, _: &DocEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.content.len(), cx);
    }

    fn select_to_doc_start(
        &mut self,
        _: &SelectToDocStart,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_to(0, cx);
    }

    fn select_to_doc_end(&mut self, _: &SelectToDocEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.content.len(), cx);
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.select_all_text(cx);
    }

    /// Delete the selection, or the range from the caret to `target`.
    fn delete_to(&mut self, target: usize, cx: &mut Context<Self>) {
        let range = if self.selected_range.is_empty() {
            let cursor = self.cursor();
            target.min(cursor)..target.max(cursor)
        } else {
            self.selected_range.clone()
        };
        self.replace(range, "", EditKind::Deleting, cx);
    }

    fn backspace(&mut self, _: &Backspace, _: &mut Window, cx: &mut Context<Self>) {
        // At the start of a list item or quote: first leave the block.
        if self.selected_range.is_empty()
            && self.cursor() == self.line_start(self.cursor())
            && self.leave_block(cx)
        {
            return;
        }
        self.delete_to(self.previous_boundary(self.cursor()), cx);
    }

    fn delete(&mut self, _: &Delete, _: &mut Window, cx: &mut Context<Self>) {
        self.delete_to(self.next_boundary(self.cursor()), cx);
    }

    fn delete_word_left(&mut self, _: &DeleteWordLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.delete_to(self.previous_word_start(self.cursor()), cx);
    }

    fn delete_word_right(&mut self, _: &DeleteWordRight, _: &mut Window, cx: &mut Context<Self>) {
        self.delete_to(self.next_word_end(self.cursor()), cx);
    }

    fn delete_to_line_start(
        &mut self,
        _: &DeleteToLineStart,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.delete_to(self.line_start(self.cursor()), cx);
    }

    fn newline(&mut self, _: &Newline, _: &mut Window, cx: &mut Context<Self>) {
        if self.multiline {
            // `enter` on an empty list item or quote line ends the block.
            let cursor = self.cursor();
            if self.selected_range.is_empty()
                && self.line_start(cursor) == self.line_end(cursor)
                && self.leave_block(cx)
            {
                return;
            }
            let range = self.selected_range.clone();
            self.replace(range, "\n", EditKind::Typing, cx);
        }
    }

    fn submit(&mut self, _: &Submit, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(TextInputEvent::Submitted);
    }

    /// What copy and cut put on the clipboard: the text, and for formatted
    /// text from a rich input also the formatting (read back only by
    /// another rich input; every other application sees the text).
    fn clipboard_item(&self) -> ClipboardItem {
        let range = self.selected_range.clone();
        let Some(rich) = self.rich.as_ref().filter(|rich| rich.formatting) else {
            return ClipboardItem::new_string(self.selected_text().to_owned());
        };
        let mut part = Content {
            text: self.content.clone(),
            styles: rich.styles.clone(),
            lines: rich.lines.clone(),
        }
        .slice(range);
        if part.lines.len() == 1 {
            // Part of one line is text, not a list item or a quote.
            part.lines[0] = LineKind::Paragraph;
        }
        let document = rich::to_document(&part.text, &part.styles, &part.lines);
        if document.is_plain() {
            return ClipboardItem::new_string(part.text);
        }
        ClipboardItem::new_string_with_json_metadata(
            document.to_plain(),
            Fragment {
                rumomail_rich: document,
            },
        )
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if !self.masked && !self.selected_range.is_empty() {
            cx.write_to_clipboard(self.clipboard_item());
        }
    }

    fn cut(&mut self, _: &Cut, _: &mut Window, cx: &mut Context<Self>) {
        if !self.masked && !self.disabled && !self.selected_range.is_empty() {
            cx.write_to_clipboard(self.clipboard_item());
            let range = self.selected_range.clone();
            self.replace(range, "", EditKind::Other, cx);
        }
    }

    /// `cmd-v`. A rich input keeps basic formatting: that of text copied
    /// from a rich input, and the lists and quotes plain text shows with
    /// markers at its line starts. Everything else is inserted as text.
    fn paste(&mut self, _: &Paste, _: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };
        let formatting = self.rich.as_ref().is_some_and(|rich| rich.formatting);
        if formatting && !self.disabled {
            let fragment = item.entries().iter().find_map(|entry| match entry {
                ClipboardEntry::String(string) => string.metadata_json::<Fragment>(),
                _ => None,
            });
            if let Some(fragment) = fragment {
                // Stored documents are untrusted input like any other.
                let content = rich::from_document(&fragment.rumomail_rich.sanitized());
                self.insert_formatted(content, cx);
                return;
            }
            if let Some(text) = item.text() {
                let text = self.sanitize(&text);
                let cursor = self.selected_range.start;
                let on_empty_line = self.line_start(cursor) == self.line_end(cursor);
                let content = if on_empty_line {
                    rich::parse_structure(&text)
                } else if let Some((head, rest)) = text.split_once('\n') {
                    // The first line continues the current one as it is.
                    let tail = rich::parse_structure(rest);
                    let mut content = Content::plain(head);
                    content.text.push('\n');
                    content.text.push_str(&tail.text);
                    content.styles = StyleRuns::plain(content.text.len());
                    content.lines.extend(tail.lines);
                    content
                } else {
                    Content::plain(&text)
                };
                if content
                    .lines
                    .iter()
                    .all(|kind| *kind == LineKind::Paragraph)
                {
                    let range = self.selected_range.clone();
                    self.replace(range, &text, EditKind::Other, cx);
                } else {
                    self.insert_formatted(content, cx);
                }
            }
            return;
        }
        if let Some(text) = item.text() {
            let range = self.selected_range.clone();
            self.replace(range, &text, EditKind::Other, cx);
        }
    }

    /// `cmd-alt-shift-v`: the clipboard's text exactly as it is, in the
    /// formatting of the place it is pasted at.
    fn paste_plain(&mut self, _: &PastePlain, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            let range = self.selected_range.clone();
            self.replace(range, &text, EditKind::Other, cx);
        }
    }

    fn undo(&mut self, _: &Undo, _: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }
        if let Some(snapshot) = self.undo_stack.pop() {
            self.redo_stack.push(self.snapshot());
            self.restore(snapshot, cx);
        }
    }

    fn redo(&mut self, _: &Redo, _: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }
        if let Some(snapshot) = self.redo_stack.pop() {
            self.undo_stack.push(self.snapshot());
            self.restore(snapshot, cx);
        }
    }

    fn restore(&mut self, snapshot: Snapshot, cx: &mut Context<Self>) {
        self.content = snapshot.content;
        if let Some(rich) = self.rich.as_mut() {
            let (styles, lines, formatting) = snapshot.rich.unwrap_or_else(|| {
                (
                    StyleRuns::plain(self.content.len()),
                    vec![LineKind::Paragraph; self.content.matches('\n').count() + 1],
                    rich.formatting,
                )
            });
            rich.styles = styles;
            rich.lines = lines;
            rich.formatting = formatting;
            rich.pending = None;
        }
        self.marked_range = None;
        self.last_edit = None;
        let end = snapshot.selection.end.min(self.content.len());
        let start = snapshot.selection.start.min(end);
        self.set_selection_internal(start..end, false);
        self.after_edit(cx);
    }

    fn focus_next_field(
        &mut self,
        _: &FocusNextField,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // `tab` in a list item nests it.
        if !self.shift_list_depth(1, cx) {
            window.focus_next(cx);
        }
    }

    fn focus_prev_field(
        &mut self,
        _: &FocusPrevField,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.shift_list_depth(-1, cx) {
            window.focus_prev(cx);
        }
    }

    fn show_character_palette(
        &mut self,
        _: &ShowCharacterPalette,
        _window: &mut Window,
        _: &mut Context<Self>,
    ) {
        #[cfg(target_os = "macos")]
        _window.show_character_palette();
    }

    // ---- mouse ----

    fn offset_for_mouse(&self, position: Point<Pixels>) -> usize {
        let Some(layout) = self.layout.as_ref() else {
            return self.content.len();
        };
        let local = point(position.x - layout.origin.x, position.y - layout.origin.y);
        if local.y < px(0.) {
            return 0;
        }
        if local.y >= layout.height() {
            return self.content.len();
        }
        self.content_offset(layout.offset_for_position(local))
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        let offset = self.offset_for_mouse(event.position);
        self.goal_x = None;
        match event.click_count {
            2 => {
                let word = self.word_range_at(offset);
                self.set_selection_internal(word, false);
                self.after_move(cx);
            }
            n if n >= 3 => {
                let range = if self.multiline {
                    self.line_start(offset)..self.line_end(offset)
                } else {
                    0..self.content.len()
                };
                self.set_selection_internal(range, false);
                self.after_move(cx);
            }
            _ => {
                self.is_selecting = true;
                if event.modifiers.shift {
                    self.select_to(offset, cx);
                } else {
                    self.move_to(offset, cx);
                }
            }
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_selecting {
            let offset = self.offset_for_mouse(event.position);
            self.select_to(offset, cx);
        }
    }
}

// ---------------------------------------------------------------------------
// Platform text input (typing, IME)
// ---------------------------------------------------------------------------

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        if self.masked {
            return None;
        }
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.content[range].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.marked_range = None;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.disabled {
            return;
        }
        let composing = self.marked_range.is_some();
        let range = range_utf16
            .as_ref()
            .map(|range| self.range_from_utf16(range))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());
        if composing {
            // The undo step was recorded when the composition started.
            let new_text = self.sanitize(new_text);
            self.splice_content(range.clone(), &new_text);
            let caret = range.start + new_text.len();
            self.marked_range = None;
            self.set_selection_internal(caret..caret, false);
            self.last_edit = None;
            self.after_edit(cx);
        } else {
            self.replace(range, new_text, EditKind::Typing, cx);
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.disabled {
            return;
        }
        let range = range_utf16
            .as_ref()
            .map(|range| self.range_from_utf16(range))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());
        if self.marked_range.is_none() {
            self.record_undo(EditKind::Other);
        }
        let new_text = self.sanitize(new_text);
        self.splice_content(range.clone(), &new_text);
        self.marked_range =
            (!new_text.is_empty()).then(|| range.start..range.start + new_text.len());
        let selection = new_selected_range_utf16
            .map(|selected| {
                // Relative to the inserted text.
                let local = |utf16: usize| {
                    let mut seen = 0;
                    let mut bytes = 0;
                    for ch in new_text.chars() {
                        if seen >= utf16 {
                            break;
                        }
                        seen += ch.len_utf16();
                        bytes += ch.len_utf8();
                    }
                    bytes
                };
                range.start + local(selected.start)..range.start + local(selected.end)
            })
            .unwrap_or(range.start + new_text.len()..range.start + new_text.len());
        self.set_selection_internal(selection, false);
        self.after_edit(cx);
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        _bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let range = self.range_from_utf16(&range_utf16);
        let layout = self.layout.as_ref()?;
        let start = layout.position_for_offset(self.to_display(range.start));
        let end = layout.position_for_offset(self.to_display(range.end));
        Some(Bounds::from_corners(
            point(layout.origin.x + start.x, layout.origin.y + start.y),
            point(
                layout.origin.x + end.x.max(start.x),
                layout.origin.y + end.y + layout.line_height,
            ),
        ))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        self.layout.as_ref()?;
        Some(self.offset_to_utf16(self.offset_for_mouse(point)))
    }
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

impl Render for TextInput {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let element = TextElement { input: cx.entity() };
        let context = match (self.multiline, self.formatting_enabled()) {
            (true, true) => "TextInput multiline rich",
            (true, false) => "TextInput multiline",
            _ => CONTEXT,
        };
        let role = if self.multiline {
            Role::MultilineTextInput
        } else if self.masked {
            Role::PasswordInput
        } else {
            Role::TextInput
        };
        let label = if self.label.is_empty() {
            self.placeholder.clone()
        } else {
            self.label.clone()
        };
        // A secret is never handed to assistive technology: a masked field
        // has an empty value whatever is typed (its role makes it a secure
        // text field). It must have a value all the same, or the adapter
        // reads the drawn text, which is the placeholder, as the value;
        // the placeholder has its own attribute.
        let value = Some(if self.masked {
            SharedString::default()
        } else {
            SharedString::from(self.content.clone())
        });
        div()
            .id("text-input")
            .key_context(context)
            .track_focus(&self.focus_handle)
            .role(role)
            .when(!label.is_empty(), |el| el.aria_label(label))
            .when_some(value, |el, value| el.aria_value(value))
            .aria_placeholder(self.placeholder.clone())
            .flex_1()
            .min_w_0()
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::bold))
            .on_action(cx.listener(Self::italic))
            .on_action(cx.listener(Self::underline))
            .on_action(cx.listener(Self::strikethrough))
            .on_action(cx.listener(Self::inline_code))
            .on_action(cx.listener(Self::bullet_list))
            .on_action(cx.listener(Self::numbered_list))
            .on_action(cx.listener(Self::block_quote))
            .on_action(cx.listener(Self::indent))
            .on_action(cx.listener(Self::outdent))
            .on_action(cx.listener(Self::paste_plain))
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::up))
            .on_action(cx.listener(Self::down))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_up))
            .on_action(cx.listener(Self::select_down))
            .on_action(cx.listener(Self::word_left))
            .on_action(cx.listener(Self::word_right))
            .on_action(cx.listener(Self::select_word_left))
            .on_action(cx.listener(Self::select_word_right))
            .on_action(cx.listener(Self::delete_word_left))
            .on_action(cx.listener(Self::delete_word_right))
            .on_action(cx.listener(Self::line_start_action))
            .on_action(cx.listener(Self::line_end_action))
            .on_action(cx.listener(Self::select_to_line_start))
            .on_action(cx.listener(Self::select_to_line_end))
            .on_action(cx.listener(Self::delete_to_line_start))
            .on_action(cx.listener(Self::doc_start))
            .on_action(cx.listener(Self::doc_end))
            .on_action(cx.listener(Self::select_to_doc_start))
            .on_action(cx.listener(Self::select_to_doc_end))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::undo))
            .on_action(cx.listener(Self::redo))
            .on_action(cx.listener(Self::newline))
            .on_action(cx.listener(Self::submit))
            .on_action(cx.listener(Self::focus_next_field))
            .on_action(cx.listener(Self::focus_prev_field))
            .on_action(cx.listener(Self::show_character_palette))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .map(|el| match (self.multiline, self.max_height) {
                // A field that scrolls gets the shared overlay scrollbar,
                // hidden when idle (standing rule): it sits in a
                // `relative` box beside the scrolling element so it does
                // not scroll away with the text.
                (true, Some(max_height)) => div()
                    .relative()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        el.max_h(max_height)
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll_handle)
                            .child(element),
                    )
                    .child(super::components::scroll::scrollbar(
                        &self.scroll_handle,
                        cx,
                    ))
                    .into_any_element(),
                _ => el.overflow_hidden().child(element).into_any_element(),
            })
    }
}

/// Paints the text, selection and caret, and registers the input handler.
struct TextElement {
    input: Entity<TextInput>,
}

struct TextPrepaint {
    lines: Vec<std::rc::Rc<WrappedLine>>,
    starts: Vec<usize>,
    tops: Vec<Pixels>,
    origin: Point<Pixels>,
    line_height: Pixels,
    selection: Vec<Bounds<Pixels>>,
    cursor: Option<Bounds<Pixels>>,
    indents: Vec<Pixels>,
    /// List and quote markers: hard line, its kind, its list number.
    markers: Vec<(usize, LineKind, Option<u32>)>,
    font_size: Pixels,
}

/// Narrowest a line is ever wrapped at, however deep it is nested.
const MIN_WRAP_WIDTH: Pixels = px(48.);

/// One shaped hard line and what it was shaped from.
struct CachedLine {
    text: String,
    runs: Vec<TextRun>,
    width: Option<Pixels>,
    font_size: Pixels,
    line: std::rc::Rc<WrappedLine>,
    /// The layout that last used it.
    used: u64,
}

/// Shaped hard lines by their text. The measuring passes and the paint
/// pass of a frame share them, and the next frame reuses every line it did
/// not change; lines unused for a few layouts are dropped.
#[derive(Default)]
pub struct LineCache {
    lines: std::collections::HashMap<u64, Vec<CachedLine>>,
    entries: usize,
    /// Bumped by every [`shape`].
    layout: u64,
    /// Lines shaped anew since [`TextInput::take_lines_shaped`] last asked.
    shaped_last: usize,
}

/// Layouts a line may go unused before it is dropped (a frame lays out up
/// to three times: measured at two widths, then painted).
const KEEP_LAYOUTS: u64 = 8;

impl LineCache {
    fn key(text: &str, width: Option<Pixels>, font_size: Pixels) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut hasher);
        width.map(|w| f32::from(w).to_bits()).hash(&mut hasher);
        f32::from(font_size).to_bits().hash(&mut hasher);
        hasher.finish()
    }

    fn take(
        &mut self,
        key: u64,
        text: &str,
        runs: &[TextRun],
        width: Option<Pixels>,
        font_size: Pixels,
    ) -> Option<std::rc::Rc<WrappedLine>> {
        let layout = self.layout;
        let found = self.lines.get_mut(&key)?.iter_mut().find(|c| {
            c.text == text && c.width == width && c.font_size == font_size && c.runs == runs
        })?;
        found.used = layout;
        Some(found.line.clone())
    }

    fn put(&mut self, key: u64, mut cached: CachedLine) {
        cached.used = self.layout;
        self.lines.entry(key).or_default().push(cached);
        self.entries += 1;
    }

    /// Start a layout of `hard_lines` lines; drop what has gone unused
    /// once the cache holds well over a document's worth.
    fn begin(&mut self, hard_lines: usize) {
        self.layout += 1;
        if self.entries > hard_lines * 3 + 64 {
            let oldest = self.layout.saturating_sub(KEEP_LAYOUTS);
            for list in self.lines.values_mut() {
                list.retain(|c| c.used >= oldest);
            }
            self.lines.retain(|_, list| !list.is_empty());
            self.entries = self.lines.values().map(Vec::len).sum();
        }
    }
}

/// Shape `display` into hard lines (soft-wrapped at `wrap_width`). With
/// `indents` (one per hard line, rich inputs) every line is wrapped at the
/// width its indentation leaves. Lines already shaped with the same text,
/// runs and width come from `cache`: typing shapes only the edited lines.
fn shape(
    display: &SharedString,
    runs: &[TextRun],
    font_size: Pixels,
    wrap_width: Option<Pixels>,
    indents: Option<&[Pixels]>,
    cache: &mut LineCache,
    window: &Window,
) -> Vec<std::rc::Rc<WrappedLine>> {
    cache.begin(display.split('\n').count());
    let mut queue: VecDeque<TextRun> = runs.iter().filter(|run| run.len > 0).cloned().collect();
    let mut out = Vec::new();
    for (ix, line) in display.split('\n').enumerate() {
        let mut line_runs = Vec::new();
        let mut need = line.len();
        while need > 0 {
            let Some(front) = queue.front_mut() else {
                break;
            };
            let take = need.min(front.len);
            line_runs.push(TextRun {
                len: take,
                ..front.clone()
            });
            front.len -= take;
            need -= take;
            if front.len == 0 {
                queue.pop_front();
            }
        }
        // The line break itself.
        if let Some(front) = queue.front_mut() {
            front.len -= 1;
            if front.len == 0 {
                queue.pop_front();
            }
        }
        let indent = indents
            .and_then(|indents| indents.get(ix).copied())
            .unwrap_or(px(0.));
        let width = wrap_width.map(|width| (width - indent).max(MIN_WRAP_WIDTH));
        let key = LineCache::key(line, width, font_size);
        if let Some(cached) = cache.take(key, line, &line_runs, width, font_size) {
            out.push(cached);
            continue;
        }
        let system = window.text_system();
        let shaped = system
            .shape_text(
                SharedString::from(line.to_owned()),
                font_size,
                &line_runs,
                width,
                None,
            )
            .ok()
            .and_then(|lines| lines.into_iter().next())
            .or_else(|| {
                system
                    .shape_text(SharedString::default(), font_size, &[], width, None)
                    .ok()
                    .and_then(|lines| lines.into_iter().next())
            });
        match shaped {
            Some(shaped) => {
                let shaped = std::rc::Rc::new(shaped);
                cache.shaped_last += 1;
                cache.put(
                    key,
                    CachedLine {
                        text: line.to_owned(),
                        runs: line_runs,
                        width,
                        font_size,
                        line: shaped.clone(),
                        used: 0,
                    },
                );
                out.push(shaped);
            }
            // Without a line for every hard line offsets would be off.
            None => return Vec::new(),
        }
    }
    out
}

fn layout_height(
    lines: &[std::rc::Rc<WrappedLine>],
    line_height: Pixels,
    min_rows: usize,
) -> Pixels {
    let rows: Pixels = lines.iter().map(|line| line.size(line_height).height).sum();
    rows.max(line_height * min_rows.max(1) as f32)
}

impl TextElement {
    /// The text to draw, its style runs, and whether it is the placeholder.
    fn display(&self, window: &Window, cx: &App) -> (SharedString, Vec<TextRun>, bool) {
        let input = self.input.read(cx);
        let style = window.text_style();
        let is_placeholder = input.content.is_empty();
        let (display, color) = if is_placeholder {
            (input.placeholder.clone(), Theme::get(cx).text_faint)
        } else {
            (input.display_text(), style.color)
        };
        let base = TextRun {
            len: display.len(),
            font: style.font(),
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let marked = (!is_placeholder)
            .then(|| input.marked_range.clone())
            .flatten()
            .map(|range| input.to_display(range.start)..input.to_display(range.end));
        if let Some(rich) = input
            .rich
            .as_ref()
            .filter(|rich| !is_placeholder && rich.styles.len() == display.len())
        {
            let theme = Theme::get(cx);
            let mut runs = Vec::new();
            for (range, run_style) in rich.styles.slices(0..display.len()) {
                let mut font = style.font();
                if run_style.has(InlineStyle::Bold) {
                    font.weight = FontWeight::BOLD;
                }
                if run_style.has(InlineStyle::Italic) {
                    font.style = FontStyle::Italic;
                }
                let code = run_style.has(InlineStyle::Code);
                if code {
                    font.family = theme.font_mono.clone();
                }
                let linked = run_style.link.is_some();
                let color = if linked { theme.accent } else { color };
                // Split at the edges of the IME composition, which is
                // underlined like in a plain input.
                let mut cuts = vec![range.start, range.end];
                if let Some(marked) = &marked {
                    cuts.extend(
                        [marked.start, marked.end]
                            .into_iter()
                            .filter(|cut| range.start < *cut && *cut < range.end),
                    );
                }
                cuts.sort_unstable();
                for pair in cuts.windows(2) {
                    let composing = marked
                        .as_ref()
                        .is_some_and(|marked| marked.start <= pair[0] && pair[1] <= marked.end);
                    let underlined = linked || composing || run_style.has(InlineStyle::Underline);
                    runs.push(TextRun {
                        len: pair[1] - pair[0],
                        font: font.clone(),
                        color,
                        background_color: code.then_some(theme.surface_active),
                        underline: underlined.then_some(UnderlineStyle {
                            color: Some(color),
                            thickness: px(1.),
                            wavy: false,
                        }),
                        strikethrough: run_style.has(InlineStyle::Strikethrough).then_some(
                            StrikethroughStyle {
                                color: Some(color),
                                thickness: px(1.),
                            },
                        ),
                    });
                }
            }
            return (display, runs, is_placeholder);
        }
        let runs = match marked {
            Some(marked) => vec![
                TextRun {
                    len: marked.start,
                    ..base.clone()
                },
                TextRun {
                    len: marked.end - marked.start,
                    underline: Some(UnderlineStyle {
                        color: Some(color),
                        thickness: px(1.),
                        wavy: false,
                    }),
                    ..base.clone()
                },
                TextRun {
                    len: display.len() - marked.end,
                    ..base
                },
            ]
            .into_iter()
            .filter(|run| run.len > 0)
            .collect(),
            None => vec![base],
        };
        (display, runs, is_placeholder)
    }
}

impl TextElement {
    /// Indentation per hard line of a rich input; `None` for plain inputs.
    fn indents(&self, is_placeholder: bool, cx: &App) -> Option<Vec<Pixels>> {
        let rich = self.input.read(cx).rich.as_ref()?;
        Some(if is_placeholder {
            // The placeholder is shown where the first line would start.
            vec![rich.lines.first().copied().map_or(px(0.), indent_of)]
        } else {
            rich.lines.iter().copied().map(indent_of).collect()
        })
    }
}

impl Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = TextPrepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let input = self.input.read(cx);
        let line_height = window.line_height();
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        if !input.multiline {
            style.size.height = line_height.into();
            return (window.request_layout(style, [], cx), ());
        }
        // Multi-line: the height depends on the width the text wraps at.
        let min_rows = input.min_rows;
        let (display, runs, is_placeholder) = self.display(window, cx);
        let indents = self.indents(is_placeholder, cx);
        let font_size = window.text_style().font_size.to_pixels(window.rem_size());
        let cache = input.line_cache.clone();
        let layout_id =
            window.request_measured_layout(style, move |known, available, window, _cx| {
                let width = known.width.or(match available.width {
                    gpui::AvailableSpace::Definite(width) => Some(width),
                    _ => None,
                });
                let lines = shape(
                    &display,
                    &runs,
                    font_size,
                    width,
                    indents.as_deref(),
                    &mut cache.borrow_mut(),
                    window,
                );
                size(
                    width.unwrap_or(px(0.)),
                    layout_height(&lines, line_height, min_rows),
                )
            });
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let (display, runs, is_placeholder) = self.display(window, cx);
        let font_size = window.text_style().font_size.to_pixels(window.rem_size());
        let line_height = window.line_height();
        let input = self.input.read(cx);
        let multiline = input.multiline;
        let wrap_width = multiline.then_some(bounds.size.width);
        let indents = self.indents(is_placeholder, cx);
        let cache = input.line_cache.clone();
        let lines = shape(
            &display,
            &runs,
            font_size,
            wrap_width,
            indents.as_deref(),
            &mut cache.borrow_mut(),
            window,
        );
        let indents = indents.unwrap_or_default();
        // Markers are drawn for empty lines too (a fresh list item).
        let markers: Vec<(usize, LineKind, Option<u32>)> = match input.rich.as_ref() {
            Some(rich) => {
                let numbers = rich::ordinals(&rich.lines);
                rich.lines
                    .iter()
                    .enumerate()
                    .filter(|(_, kind)| **kind != LineKind::Paragraph)
                    .map(|(ix, kind)| (ix, *kind, numbers[ix]))
                    .collect()
            }
            None => Vec::new(),
        };

        let mut starts = Vec::with_capacity(lines.len());
        let mut tops = Vec::with_capacity(lines.len());
        let (mut start, mut top) = (0usize, px(0.));
        for line in &lines {
            starts.push(start);
            tops.push(top);
            start += line.len() + 1;
            top += line.size(line_height).height;
        }

        let snapshot = LayoutSnapshot {
            lines,
            starts,
            tops,
            line_height,
            origin: bounds.origin,
            indents,
        };
        let (cursor_offset, selection_range) = if is_placeholder {
            (0, 0..0)
        } else {
            (
                input.to_display(input.cursor()),
                input.to_display(input.selected_range.start)
                    ..input.to_display(input.selected_range.end),
            )
        };
        let cursor_position = snapshot.position_for_offset(cursor_offset);
        let focused = input.focus_handle.is_focused(window);
        let show_cursor = focused && input.cursor_visible && !input.disabled;
        let reveal = input.reveal_cursor;
        let mut scroll_x = input.scroll_x;
        let scroll_handle = input.scroll_handle.clone();
        let has_internal_scroll = multiline && input.max_height.is_some();
        let scroll_parent = input.scroll_parent.clone().filter(|_| multiline);

        // Keep the caret in view.
        if !multiline {
            let visible = bounds.size.width - px(2.);
            if cursor_position.x - scroll_x > visible {
                scroll_x = cursor_position.x - visible;
            }
            if cursor_position.x - scroll_x < px(0.) {
                scroll_x = cursor_position.x;
            }
            let content_width = snapshot.lines.first().map_or(px(0.), |line| line.width());
            scroll_x = scroll_x
                .min((content_width - visible).max(px(0.)))
                .max(px(0.));
        } else if has_internal_scroll && reveal {
            let viewport = scroll_handle.bounds().size.height;
            let mut offset = scroll_handle.offset();
            let scrolled = -offset.y;
            if cursor_position.y < scrolled {
                offset.y = -cursor_position.y;
            } else if cursor_position.y + line_height > scrolled + viewport {
                offset.y = -(cursor_position.y + line_height - viewport);
            }
            if offset != scroll_handle.offset() {
                scroll_handle.set_offset(offset);
                window.request_animation_frame();
            }
        } else if let Some(parent) = scroll_parent.filter(|_| reveal) {
            // The input grows inside `parent`: scroll that so the caret's
            // line is inside its viewport. `bounds` already include the
            // parent's current offset.
            let viewport = parent.bounds();
            let top = bounds.origin.y + cursor_position.y;
            let bottom = top + line_height;
            let mut offset = parent.offset();
            if viewport.size.height > px(0.) {
                if top < viewport.top() {
                    offset.y += viewport.top() - top;
                } else if bottom > viewport.bottom() {
                    offset.y -= bottom - viewport.bottom();
                }
            }
            let max = parent.max_offset().y.max(px(0.));
            offset.y = offset.y.clamp(-max, px(0.));
            if offset != parent.offset() {
                parent.set_offset(offset);
                window.request_animation_frame();
            }
        }

        let origin = point(bounds.origin.x - scroll_x, bounds.origin.y);
        let mut selection = Vec::new();
        if !selection_range.is_empty() {
            for (ix, line) in snapshot.lines.iter().enumerate() {
                let line_start = snapshot.starts[ix];
                let line_end = line_start + line.len();
                if selection_range.end < line_start || selection_range.start > line_end {
                    continue;
                }
                let from = selection_range.start.max(line_start);
                let to = selection_range.end.min(line_end);
                let a = snapshot.position_for_offset(from);
                let b = snapshot.position_for_offset(to);
                // The selection continues past this hard line's newline.
                let tail = if selection_range.end > line_end {
                    px(5.)
                } else {
                    px(0.)
                };
                let right_edge = bounds.size.width.max(b.x);
                // Wrapped rows start at the line's indentation.
                let origin = point(origin.x + snapshot.indent(ix), origin.y);
                let (a, b) = (
                    point(a.x - snapshot.indent(ix), a.y),
                    point(b.x - snapshot.indent(ix), b.y),
                );
                let right_edge = right_edge - snapshot.indent(ix);
                if a.y == b.y {
                    selection.push(Bounds::from_corners(
                        point(origin.x + a.x, origin.y + a.y),
                        point(origin.x + b.x + tail, origin.y + a.y + line_height),
                    ));
                } else {
                    selection.push(Bounds::from_corners(
                        point(origin.x + a.x, origin.y + a.y),
                        point(origin.x + right_edge, origin.y + a.y + line_height),
                    ));
                    if b.y > a.y + line_height {
                        selection.push(Bounds::from_corners(
                            point(origin.x, origin.y + a.y + line_height),
                            point(origin.x + right_edge, origin.y + b.y),
                        ));
                    }
                    selection.push(Bounds::from_corners(
                        point(origin.x, origin.y + b.y),
                        point(origin.x + b.x + tail, origin.y + b.y + line_height),
                    ));
                }
            }
        }
        let cursor = show_cursor.then(|| {
            Bounds::new(
                point(
                    origin.x + cursor_position.x,
                    origin.y + cursor_position.y + px(1.),
                ),
                size(px(1.5), line_height - px(2.)),
            )
        });

        let LayoutSnapshot {
            lines,
            starts,
            tops,
            indents,
            ..
        } = snapshot;
        self.input.update(cx, |input, _| {
            input.scroll_x = scroll_x;
            input.reveal_cursor = false;
        });
        TextPrepaint {
            lines,
            starts,
            tops,
            origin,
            line_height,
            selection,
            cursor,
            indents,
            markers,
            font_size,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        let theme = Theme::get(cx);
        let (selection_color, cursor_color) = (theme.text_selection, theme.accent);
        let (marker_color, quote_color) = (theme.text_muted, theme.border_strong);
        let line_height = prepaint.line_height;
        let origin = prepaint.origin;
        let font_size = prepaint.font_size;
        let lines = std::mem::take(&mut prepaint.lines);
        let tops = std::mem::take(&mut prepaint.tops);
        let indents = std::mem::take(&mut prepaint.indents);
        let markers = std::mem::take(&mut prepaint.markers);
        let selection = std::mem::take(&mut prepaint.selection);
        let cursor = prepaint.cursor.take();
        let indent = |ix: usize| indents.get(ix).copied().unwrap_or(px(0.));
        let marker_font = window.text_style().font();

        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for quad in selection {
                window.paint_quad(fill(quad, selection_color));
            }
            for (ix, kind, number) in markers {
                let (Some(line), Some(top)) = (lines.get(ix), tops.get(ix)) else {
                    continue;
                };
                let label = match (kind, number) {
                    (LineKind::Quote, _) => {
                        // One bar down the whole (wrapped) line; bars of
                        // neighbouring quote lines join up.
                        window.paint_quad(fill(
                            Bounds::new(
                                point(origin.x + px(3.), origin.y + *top),
                                size(px(2.), line.size(line_height).height),
                            ),
                            quote_color,
                        ));
                        continue;
                    }
                    (LineKind::Numbered(_), Some(number)) => format!("{number}."),
                    _ => "•".to_owned(),
                };
                let run = TextRun {
                    len: label.len(),
                    font: marker_font.clone(),
                    color: marker_color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let shaped = window
                    .text_system()
                    .shape_line(label.into(), font_size, &[run], None);
                let x = origin.x + indent(ix) - px(6.) - shaped.width;
                shaped
                    .paint(
                        point(x.max(origin.x), origin.y + *top),
                        line_height,
                        TextAlign::Left,
                        None,
                        window,
                        cx,
                    )
                    .ok();
            }
            // Only the lines in view are painted (a long draft scrolls).
            let visible = window.content_mask().bounds;
            for (ix, (line, top)) in lines.iter().zip(&tops).enumerate() {
                let at = point(origin.x + indent(ix), origin.y + *top);
                let height = line.size(line_height).height;
                if at.y + height < visible.origin.y || at.y > visible.origin.y + visible.size.height
                {
                    continue;
                }
                // Inline code has a background.
                line.paint_background(at, line_height, TextAlign::Left, None, window, cx)
                    .ok();
                // A shaping/paint failure only loses this line's glyphs.
                line.paint(at, line_height, TextAlign::Left, None, window, cx)
                    .ok();
            }
            if let Some(cursor) = cursor {
                window.paint_quad(fill(cursor, cursor_color));
            }
        });

        let starts = std::mem::take(&mut prepaint.starts);
        self.input.update(cx, |input, _| {
            input.layout = Some(LayoutSnapshot {
                lines,
                starts,
                tops,
                line_height,
                origin,
                indents,
            });
        });
    }
}

// ---------------------------------------------------------------------------
// TextField: the standard bordered box around a TextInput
// ---------------------------------------------------------------------------

/// A [`TextInput`] with chrome: border, focus ring, optional leading label or
/// icon and trailing element. Clicking anywhere in the box focuses the input.
#[derive(IntoElement)]
pub struct TextField {
    input: Entity<TextInput>,
    label: Option<SharedString>,
    icon: Option<IconName>,
    trailing: Option<AnyElement>,
    invalid: bool,
    borderless: bool,
}

impl TextField {
    pub fn new(input: &Entity<TextInput>) -> Self {
        Self {
            input: input.clone(),
            label: None,
            icon: None,
            trailing: None,
            invalid: false,
            borderless: false,
        }
    }
    /// A faint inline label before the text (`To`, `Subject`).
    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.label = Some(label.into());
        self
    }
    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }
    /// Element after the text (key hint, clear button, spinner).
    pub fn trailing(mut self, trailing: impl IntoElement) -> Self {
        self.trailing = Some(trailing.into_any_element());
        self
    }
    /// Draw the border in the danger colour.
    pub fn invalid(mut self, invalid: bool) -> Self {
        self.invalid = invalid;
        self
    }
    /// No border or background: for rows separated by hairlines (composer
    /// header fields, the palette's query row).
    pub fn borderless(mut self) -> Self {
        self.borderless = true;
        self
    }
}

impl RenderOnce for TextField {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        // The visible label names the field for assistive technology too,
        // unless the input was given a name of its own.
        if let Some(label) = self.label.clone()
            && self.input.read(cx).label.is_empty()
        {
            self.input.update(cx, |input, _| input.label = label);
        }
        let theme = Theme::get(cx);
        let input = self.input.read(cx);
        let focus_handle = input.focus_handle.clone();
        let focused = focus_handle.is_focused(window);
        let multiline = input.multiline;
        let disabled = input.disabled;
        let border = if self.invalid {
            theme.danger
        } else if focused {
            theme.border_focused
        } else {
            theme.border_strong
        };
        let (label_color, icon_color) = (theme.text_faint, theme.text_faint);
        // The visible label names the field for assistive technology too,
        // unless the input was given a name of its own.
        div()
            .id(("text-field", self.input.entity_id()))
            .flex()
            .gap(space::S2)
            .w_full()
            .min_w_0()
            .font_family(theme.font_ui.clone())
            .text_size(text_size::BASE)
            .line_height(px(20.))
            .text_color(theme.text)
            .cursor(CursorStyle::IBeam)
            .map(|el| {
                if multiline {
                    el.items_start().py(space::S1_5)
                } else {
                    el.items_center().h(theme.control_height)
                }
            })
            .when(!self.borderless, |el| {
                el.px(space::S2)
                    .rounded(radius::MD)
                    .border_1()
                    .border_color(border)
                    .bg(theme.background)
            })
            .when(disabled, |el| el.opacity(0.55))
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                window.focus(&focus_handle, cx);
            })
            .when_some(self.icon, |el, icon| {
                el.child(Icon::new(icon).size(px(14.)).color(icon_color))
            })
            .when_some(self.label, |el, label| {
                el.child(div().flex_none().text_color(label_color).child(label))
            })
            .child(self.input.clone())
            .when_some(self.trailing, |el, trailing| {
                el.child(div().flex().flex_none().items_center().child(trailing))
            })
    }
}
