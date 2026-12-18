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

use crate::theme::{Theme, radius, space, text as text_size};
use gpui::{
    AnyElement, App, Bounds, ClipboardItem, ContentMask, Context, CursorStyle, Element, ElementId,
    ElementInputHandler, Entity, EntityInputHandler, EventEmitter, FocusHandle, Focusable,
    GlobalElementId, InspectorElementId, IntoElement, KeyBinding, LayoutId, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, RenderOnce, ScrollHandle,
    SharedString, Style, Subscription, Task, TextAlign, TextRun, UTF16Selection, UnderlineStyle,
    Window, WrappedLine, actions, div, fill, point, prelude::*, px, relative, size,
};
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
    ]
);

/// Key context of every input.
pub const CONTEXT: &str = "TextInput";
const MULTILINE: &str = "TextInput && multiline";
const SINGLE_LINE: &str = "TextInput && !multiline";

/// The editing keymap (macOS conventions), as `(keys, context, action)`.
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
        KeyBinding::new("ctrl-cmd-space", ShowCharacterPalette, c),
        KeyBinding::new("tab", FocusNextField, c),
        KeyBinding::new("shift-tab", FocusPrevField, c),
        KeyBinding::new("enter", Submit, Some(SINGLE_LINE)),
        KeyBinding::new("enter", Newline, m),
        KeyBinding::new("shift-enter", Newline, m),
        KeyBinding::new("up", Up, m),
        KeyBinding::new("down", Down, m),
        KeyBinding::new("ctrl-p", Up, m),
        KeyBinding::new("ctrl-n", Down, m),
        KeyBinding::new("shift-up", SelectUp, m),
        KeyBinding::new("shift-down", SelectDown, m),
    ]
}

/// Install the editing keymap. Called once from `app::init`.
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys(key_bindings());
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
}

const UNDO_LIMIT: usize = 200;
const COALESCE_WINDOW: Duration = Duration::from_millis(1200);
const BLINK_INTERVAL: Duration = Duration::from_millis(530);
const MASK_CHAR: char = '•';

/// What the last paint laid out; used for hit-testing and vertical motion.
struct LayoutSnapshot {
    lines: Vec<WrappedLine>,
    /// Display-text byte offset at which each hard line starts.
    starts: Vec<usize>,
    /// Top of each hard line relative to the text origin.
    tops: Vec<Pixels>,
    line_height: Pixels,
    /// Window position of the first line's top-left (includes scroll).
    origin: Point<Pixels>,
}

impl LayoutSnapshot {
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
        point(position.x, position.y + self.tops[ix])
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
        let local = point(position.x, position.y - self.tops[ix]);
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
    /// Remembered column for consecutive up/down moves.
    goal_x: Option<Pixels>,
    reveal_cursor: bool,
    is_selecting: bool,
    cursor_visible: bool,
    blink_task: Option<Task<()>>,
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
            goal_x: None,
            reveal_cursor: false,
            is_selecting: false,
            cursor_visible: false,
            blink_task: None,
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
    /// A multi-line input taller than this scrolls instead of growing.
    pub fn max_height(mut self, height: Pixels) -> Self {
        self.max_height = Some(height);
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
        self.content = text;
        self.marked_range = None;
        self.set_selection_internal(self.content.len()..self.content.len(), false);
        self.after_edit(cx);
    }

    /// Empty the field and forget its undo history (after a submit).
    pub fn clear(&mut self, cx: &mut Context<Self>) {
        let changed = !self.content.is_empty();
        self.content.clear();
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
        }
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
        self.content.replace_range(range.clone(), &new_text);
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
            let range = self.selected_range.clone();
            self.replace(range, "\n", EditKind::Typing, cx);
        }
    }

    fn submit(&mut self, _: &Submit, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(TextInputEvent::Submitted);
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if !self.masked && !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(self.selected_text().to_owned()));
        }
    }

    fn cut(&mut self, _: &Cut, _: &mut Window, cx: &mut Context<Self>) {
        if !self.masked && !self.disabled && !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(self.selected_text().to_owned()));
            let range = self.selected_range.clone();
            self.replace(range, "", EditKind::Other, cx);
        }
    }

    fn paste(&mut self, _: &Paste, _: &mut Window, cx: &mut Context<Self>) {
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
        window.focus_next(cx);
    }

    fn focus_prev_field(
        &mut self,
        _: &FocusPrevField,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus_prev(cx);
    }

    fn show_character_palette(
        &mut self,
        _: &ShowCharacterPalette,
        window: &mut Window,
        _: &mut Context<Self>,
    ) {
        window.show_character_palette();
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
            self.content.replace_range(range.clone(), &new_text);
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
        self.content.replace_range(range.clone(), &new_text);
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
        let context = if self.multiline {
            "TextInput multiline"
        } else {
            CONTEXT
        };
        div()
            .id("text-input")
            .key_context(context)
            .track_focus(&self.focus_handle)
            .flex_1()
            .min_w_0()
            .cursor(CursorStyle::IBeam)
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
                (true, Some(max_height)) => el
                    .max_h(max_height)
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .child(element),
                _ => el.overflow_hidden().child(element),
            })
    }
}

/// Paints the text, selection and caret, and registers the input handler.
struct TextElement {
    input: Entity<TextInput>,
}

struct TextPrepaint {
    lines: Vec<WrappedLine>,
    starts: Vec<usize>,
    tops: Vec<Pixels>,
    origin: Point<Pixels>,
    line_height: Pixels,
    selection: Vec<Bounds<Pixels>>,
    cursor: Option<Bounds<Pixels>>,
}

/// Shape `display` into hard lines (soft-wrapped at `wrap_width`).
fn shape(
    display: &SharedString,
    runs: &[TextRun],
    font_size: Pixels,
    wrap_width: Option<Pixels>,
    window: &Window,
) -> Vec<WrappedLine> {
    window
        .text_system()
        .shape_text(display.clone(), font_size, runs, wrap_width, None)
        .map(|lines| lines.into_vec())
        .unwrap_or_default()
}

fn layout_height(lines: &[WrappedLine], line_height: Pixels, min_rows: usize) -> Pixels {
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
        let (display, runs, _) = self.display(window, cx);
        let font_size = window.text_style().font_size.to_pixels(window.rem_size());
        let layout_id =
            window.request_measured_layout(style, move |known, available, window, _cx| {
                let width = known.width.or(match available.width {
                    gpui::AvailableSpace::Definite(width) => Some(width),
                    _ => None,
                });
                let lines = shape(&display, &runs, font_size, width, window);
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
        let lines = shape(&display, &runs, font_size, wrap_width, window);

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
        let line_height = prepaint.line_height;
        let origin = prepaint.origin;
        let lines = std::mem::take(&mut prepaint.lines);
        let tops = std::mem::take(&mut prepaint.tops);
        let selection = std::mem::take(&mut prepaint.selection);
        let cursor = prepaint.cursor.take();

        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for quad in selection {
                window.paint_quad(fill(quad, selection_color));
            }
            for (line, top) in lines.iter().zip(&tops) {
                // A shaping/paint failure only loses this line's glyphs.
                line.paint(
                    point(origin.x, origin.y + *top),
                    line_height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                )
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
