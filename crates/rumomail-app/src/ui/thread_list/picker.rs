//! A filterable pick list, and the window layer the panes show it in.
//!
//! [`Picker`] is the generic view: a text field, rows that narrow as you
//! type, `up`/`down` to move, `enter` to choose, `cmd-enter` to choose and
//! keep the list open, `escape` to close. It knows nothing about mail; the
//! owner supplies [`PickerItem`]s and reacts to [`PickerEvent`].
//!
//! The thread list and the reader each host their pickers themselves (they
//! cannot add a variant to the shell's overlay enum). [`window_layer`] draws
//! a hosted view over the whole window, and the hosting pane renders it
//! *outside* its `MailNav` element so single-letter shortcuts cannot fire
//! while the filter field has focus.

use crate::keymap::{Cancel, SelectNext, SelectPrev};
use crate::theme::{Theme, space, text};
use crate::ui::components::{Icon, IconName, KeyHint, ListRow, ModalFrame, ScrollArea, motion};
use crate::ui::text_input::{TextField, TextInput, TextInputEvent};
use gpui::{
    AnyElement, App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Global,
    Hsla, KeyBinding, MouseButton, ScrollHandle, SharedString, Subscription, Window, actions,
    anchored, deferred, div, point, prelude::*, px,
};

actions!(
    rumomail_picker,
    [
        /// `cmd-enter`: choose the highlighted row and keep the picker open.
        ChooseAndStay,
    ]
);

/// Key context of every [`Picker`].
pub const CONTEXT: &str = "RumoMailPicker";

struct PickerKeysBound;
impl Global for PickerKeysBound {}

/// Bind the picker's own keys once per app.
fn bind_keys(cx: &mut App) {
    if cx.has_global::<PickerKeysBound>() {
        return;
    }
    cx.set_global(PickerKeysBound);
    crate::keymap::bind_local_keys(
        cx,
        [KeyBinding::new("cmd-enter", ChooseAndStay, Some(CONTEXT))],
    );
}

/// Whether the things being edited already carry a row's label.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mark {
    /// The picker has no check column (move, links).
    #[default]
    Hidden,
    None,
    Some,
    All,
}

/// One row. Everything is a ready-to-draw string: rows are rebuilt only when
/// the underlying data changes, never per frame.
#[derive(Clone, Debug, PartialEq)]
pub struct PickerItem {
    pub title: SharedString,
    /// Faint text on the right (the group or account the row belongs to).
    pub detail: SharedString,
    pub color: Option<Hsla>,
    pub icon: Option<IconName>,
    pub mark: Mark,
    /// Lower-cased text the filter matches against.
    haystack: String,
    /// Listed whatever the filter text is (a row made *from* that text,
    /// such as the snooze picker's typed time).
    always: bool,
}

impl PickerItem {
    pub fn new(title: impl Into<SharedString>, detail: impl Into<SharedString>) -> Self {
        let title: SharedString = title.into();
        let detail: SharedString = detail.into();
        let haystack = format!("{title} {detail}").to_lowercase();
        Self {
            title,
            detail,
            color: None,
            icon: None,
            mark: Mark::Hidden,
            haystack,
            always: false,
        }
    }
    pub fn color(mut self, color: Option<Hsla>) -> Self {
        self.color = color;
        self
    }
    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }
    pub fn mark(mut self, mark: Mark) -> Self {
        self.mark = mark;
        self
    }
    /// List this row whatever the filter text is, after the matching rows.
    pub fn always_listed(mut self) -> Self {
        self.always = true;
        self
    }
}

/// Indices of the items matching `query` (every word must occur), best
/// first: titles starting with the query, then titles with a word starting
/// with it, then the rest; original order within each group.
pub fn filter_items(items: &[PickerItem], query: &str) -> Vec<usize> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return (0..items.len()).collect();
    }
    let words: Vec<&str> = query.split_whitespace().collect();
    let mut matches: Vec<(u8, usize)> = items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.always || words.iter().all(|word| item.haystack.contains(word)))
        .map(|(ix, item)| {
            let title = item.title.to_lowercase();
            let rank = if item.always {
                3
            } else if title.starts_with(&query) {
                0
            } else if title
                .split(|c: char| !c.is_alphanumeric())
                .any(|part| part.starts_with(words[0]))
            {
                1
            } else {
                2
            };
            (rank, ix)
        })
        .collect();
    matches.sort_by_key(|(rank, ix)| (*rank, *ix));
    matches.into_iter().map(|(_, ix)| ix).collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PickerEvent {
    /// The row at `index` (into the items given to the picker) was chosen.
    Chosen { index: usize, keep_open: bool },
    /// The text in the filter field changed (for pickers whose rows depend
    /// on it; answer with [`Picker::set_items`]).
    QueryChanged(String),
}

const ROW_HEIGHT: f32 = 30.;
/// The most rows shown before the list scrolls.
const MAX_VISIBLE_ROWS: usize = 10;

/// The list's height for `rows` matches.
pub fn list_height(rows: usize) -> f32 {
    ROW_HEIGHT * rows.clamp(1, MAX_VISIBLE_ROWS) as f32 + 8.
}

/// The chip that says what a thread-scoped picker or command applies to:
/// the subject for one conversation, "N conversations" for several.
pub fn context_chip(subjects: &[String], count: usize) -> Option<SharedString> {
    match count {
        0 => None,
        1 => subjects.first().map(|subject| {
            let subject = subject.trim();
            if subject.is_empty() {
                "(no subject)".into()
            } else {
                crate::ui::thread_list::row::one_line(subject)
            }
        }),
        n => Some(format!("{n} conversations").into()),
    }
}

pub struct Picker {
    input: Entity<TextInput>,
    items: Vec<PickerItem>,
    matches: Vec<usize>,
    selected: usize,
    scroll: ScrollHandle,
    empty_text: SharedString,
    /// Shown in the footer: what `enter` does.
    confirm_hint: SharedString,
    /// What `cmd-enter` does; `None` hides the hint.
    stay_hint: Option<SharedString>,
    /// A remark at the right of the footer.
    footer_note: Option<SharedString>,
    /// A confirmation: the header is this question instead of a filter
    /// field, and typing filters nothing (see [`Picker::question`]).
    question: Option<SharedString>,
    /// What the choice applies to, shown as a chip in the header (A22):
    /// a conversation's subject or "3 conversations".
    context: Option<SharedString>,
    /// The list's height, sized to the rows and moved with the A7 spring
    /// when the filter changes how many there are (A22). `None` until the
    /// first frame: a picker opens at its size, without a morph.
    height: Option<motion::Animated>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PickerEvent> for Picker {}
impl EventEmitter<DismissEvent> for Picker {}

impl Focusable for Picker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl Picker {
    pub fn new(
        placeholder: impl Into<SharedString>,
        items: Vec<PickerItem>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        bind_keys(cx);
        let placeholder: SharedString = placeholder.into();
        let input = cx.new(|cx| TextInput::single_line(window, cx).placeholder(placeholder));
        let subscription = cx.subscribe_in(&input, window, Self::on_input_event);
        let matches = (0..items.len()).collect();
        Self {
            input,
            items,
            matches,
            selected: 0,
            scroll: ScrollHandle::new(),
            empty_text: "Nothing matches".into(),
            confirm_hint: "choose".into(),
            stay_hint: None,
            footer_note: None,
            question: None,
            context: None,
            height: None,
            _subscriptions: vec![subscription],
        }
    }

    /// Show what the choice applies to (a subject, "3 conversations").
    pub fn context(mut self, context: impl Into<SharedString>) -> Self {
        self.context = Some(context.into()).filter(|c| !c.is_empty());
        self
    }

    /// Change the context chip of an open picker.
    pub fn set_context(&mut self, context: Option<SharedString>, cx: &mut Context<Self>) {
        let context = context.filter(|c| !c.is_empty());
        if self.context != context {
            self.context = context;
            cx.notify();
        }
    }

    pub fn context_text(&self) -> Option<&SharedString> {
        self.context.as_ref()
    }

    /// The list height the rows ask for: one to ten rows (A22: sized to the
    /// content up to a maximum).
    pub fn content_height(&self) -> f32 {
        list_height(self.matches.len())
    }

    /// The height drawn this frame (the spring's value; tests).
    pub fn drawn_height(&self) -> Option<f32> {
        self.height.map(|h| h.value())
    }

    pub fn empty_text(mut self, text: impl Into<SharedString>) -> Self {
        self.empty_text = text.into();
        self
    }
    pub fn confirm_hint(mut self, hint: impl Into<SharedString>) -> Self {
        self.confirm_hint = hint.into();
        self
    }
    pub fn stay_hint(mut self, hint: impl Into<SharedString>) -> Self {
        self.stay_hint = Some(hint.into());
        self
    }
    pub fn footer_note(mut self, note: impl Into<SharedString>) -> Self {
        self.footer_note = Some(note.into());
        self
    }
    /// Ask `question` (Block …? Unsubscribe …?) over the choices. The
    /// keyboard stays in the (hidden) field so the picker's keys work, but
    /// what is typed does not filter the answers.
    pub fn question(mut self, question: impl Into<SharedString>) -> Self {
        self.question = Some(question.into());
        self
    }

    /// The text in the filter field.
    pub fn query(&self, cx: &App) -> String {
        self.input.read(cx).text().to_owned()
    }

    /// Replace the rows (the data changed underneath an open picker). The
    /// filter text is kept and the highlight stays on the same item.
    pub fn set_items(&mut self, items: Vec<PickerItem>, cx: &mut Context<Self>) {
        let current = self.matches.get(self.selected).copied();
        self.items = items;
        self.matches = filter_items(&self.items, self.input.read(cx).text());
        self.selected = current
            .and_then(|ix| self.matches.iter().position(|m| *m == ix))
            .unwrap_or(0);
        cx.notify();
    }

    pub fn items(&self) -> &[PickerItem] {
        &self.items
    }

    /// Titles of the rows currently listed, in display order.
    pub fn visible_titles(&self) -> Vec<String> {
        self.matches
            .iter()
            .map(|ix| self.items[*ix].title.to_string())
            .collect()
    }

    /// The highlighted item, as an index into [`Self::items`].
    pub fn selected_item(&self) -> Option<usize> {
        self.matches.get(self.selected).copied()
    }

    fn on_input_event(
        &mut self,
        input: &Entity<TextInput>,
        event: &TextInputEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TextInputEvent::Changed if self.question.is_some() => {}
            TextInputEvent::Changed => {
                let query = input.read(cx).text().to_owned();
                self.matches = filter_items(&self.items, &query);
                self.selected = 0;
                self.reveal_selected();
                cx.emit(PickerEvent::QueryChanged(query));
                cx.notify();
            }
            TextInputEvent::Submitted => self.choose(false, cx),
            _ => {}
        }
    }

    fn reveal_selected(&self) {
        let top = ROW_HEIGHT * self.selected as f32;
        let viewport = f32::from(self.scroll.bounds().size.height);
        let mut offset = self.scroll.offset();
        let scrolled = -f32::from(offset.y);
        if top < scrolled {
            offset.y = px(-top);
        } else if viewport > 0. && top + ROW_HEIGHT > scrolled + viewport {
            offset.y = px(-(top + ROW_HEIGHT - viewport));
        } else {
            return;
        }
        self.scroll.set_offset(offset);
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.matches.is_empty() {
            return;
        }
        let count = self.matches.len() as isize;
        self.selected = (self.selected as isize + delta).rem_euclid(count) as usize;
        self.reveal_selected();
        // Keyboard focus stays in the text field; say where the cursor is.
        crate::ui::a11y::announce(self.spoken_row(self.selected), cx);
        cx.notify();
    }

    /// A row as a screen reader says it, with its check state.
    fn spoken_row(&self, row: usize) -> SharedString {
        let Some(item) = self.matches.get(row).and_then(|ix| self.items.get(*ix)) else {
            return SharedString::default();
        };
        let mut text = item.title.to_string();
        if !item.detail.is_empty() {
            text.push_str(&format!(", {}", item.detail));
        }
        text.push_str(match item.mark {
            Mark::Hidden => "",
            Mark::None => ", not applied",
            Mark::Some => ", applied to some",
            Mark::All => ", applied",
        });
        text.into()
    }

    fn choose(&mut self, keep_open: bool, cx: &mut Context<Self>) {
        let Some(index) = self.selected_item() else {
            return;
        };
        cx.emit(PickerEvent::Chosen { index, keep_open });
        if !keep_open {
            cx.emit(DismissEvent);
        }
    }

    fn render_row(&self, row: usize, item_ix: usize, cx: &mut Context<Self>) -> ListRow {
        let theme = Theme::get(cx);
        let item = &self.items[item_ix];
        let mark = match item.mark {
            Mark::Hidden => None,
            Mark::All => Some(
                Icon::new(IconName::Check)
                    .size(px(13.))
                    .color(theme.accent)
                    .into_any_element(),
            ),
            Mark::Some => Some(
                div()
                    .w(px(8.))
                    .h(px(2.))
                    .rounded_full()
                    .bg(theme.text_muted)
                    .into_any_element(),
            ),
            Mark::None => Some(div().into_any_element()),
        };
        ListRow::new(("picker-row", row))
            .selected(row == self.selected)
            .label(self.spoken_row(row))
            .position(row + 1, self.matches.len())
            .height(px(ROW_HEIGHT))
            .when_some(mark, |el, mark| {
                el.leading(
                    div()
                        .w(px(14.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(mark),
                )
            })
            .when_some(item.icon, |el, icon| {
                el.child(Icon::new(icon).size(px(13.)).color(theme.text_faint))
            })
            .when_some(item.color, |el, color| {
                el.child(div().flex_none().size(px(8.)).rounded_full().bg(color))
            })
            .child(div().min_w_0().truncate().child(item.title.clone()))
            .when(!item.detail.is_empty(), |el| {
                el.trailing(
                    div()
                        .max_w(px(180.))
                        .truncate()
                        .text_size(text::XS)
                        .text_color(theme.text_faint)
                        .child(item.detail.clone()),
                )
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.selected = row;
                this.choose(false, cx);
            }))
    }
}

impl Render for Picker {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        // A22: sized to the rows, the change carried by the spring.
        let target = self.content_height();
        let now = motion::now(cx);
        let reduce_motion = motion::prefs(cx).reduce_motion;
        let spring = self
            .height
            .get_or_insert_with(|| motion::Animated::new(target, motion::SpringConfig::SNAPPY));
        if spring.target() != target {
            spring.set_target(target, now);
        }
        if spring.advance(now, reduce_motion) {
            window.request_animation_frame();
        }
        let height = spring.value().max(ROW_HEIGHT);
        let rows: Vec<ListRow> = self
            .matches
            .iter()
            .enumerate()
            .map(|(row, item_ix)| self.render_row(row, *item_ix, cx))
            .collect();
        let empty = rows.is_empty();
        let hint = |keys: &str, label: SharedString| {
            div()
                .flex()
                .items_center()
                .gap(space::S1)
                .text_size(text::XS)
                .text_color(theme.text_faint)
                .child(KeyHint::keys(keys).subtle())
                .child(label)
        };
        div()
            .key_context(CONTEXT)
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.move_selection(1, cx)))
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.move_selection(-1, cx)))
            .on_action(cx.listener(|this, _: &ChooseAndStay, _, cx| {
                if this.stay_hint.is_some() {
                    this.choose(true, cx);
                }
            }))
            .on_action(cx.listener(|_, _: &Cancel, _, cx| cx.emit(DismissEvent)))
            .child(
                ModalFrame::new()
                    .label(self.confirm_hint.clone())
                    .width(px(460.))
                    .max_height(px(420.))
                    .flush()
                    .header(match &self.question {
                        None => div()
                            .p(space::S2)
                            .flex()
                            .items_center()
                            .gap(space::S2)
                            .child(
                                div().flex_1().min_w_0().child(
                                    TextField::new(&self.input)
                                        .icon(IconName::Search)
                                        .borderless(),
                                ),
                            )
                            .when_some(self.context.clone(), |el, context| {
                                el.child(context_chip_element(context, &theme))
                            }),
                        Some(question) => div()
                            .px(space::S4)
                            .py(space::S3)
                            .text_size(crate::theme::text::BASE)
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child(crate::ui::a11y::text("picker-question", question.clone()))
                            // Drawn (it holds the keyboard) but not seen.
                            .child(
                                div()
                                    .h(px(0.))
                                    .overflow_hidden()
                                    .child(TextField::new(&self.input).borderless()),
                            ),
                    })
                    .child(if empty {
                        div()
                            .p(space::S5)
                            .text_color(theme.text_faint)
                            .child(crate::ui::a11y::text(
                                "picker-empty",
                                self.empty_text.clone(),
                            ))
                            .into_any_element()
                    } else {
                        div()
                            .h(px(height))
                            .max_h_full()
                            .py(space::S1)
                            .child(
                                ScrollArea::new("picker-rows", &self.scroll).child(
                                    div()
                                        // A20: the choices are a list box.
                                        .id("picker-choices")
                                        .role(gpui::Role::ListBox)
                                        .aria_label("Choices")
                                        .flex()
                                        .flex_col()
                                        .flex_none()
                                        .pl(space::S1)
                                        .pr(space::S3)
                                        .children(rows),
                                ),
                            )
                            .into_any_element()
                    })
                    .footer(
                        div()
                            .flex()
                            .items_center()
                            .gap(space::S4)
                            .child(hint("enter", self.confirm_hint.clone()))
                            .when_some(self.stay_hint.clone(), |el, label| {
                                el.child(hint("cmd-enter", label))
                            })
                            .child(hint("escape", "close".into()))
                            .when_some(self.footer_note.clone(), |el, note| {
                                el.child(div().flex_1()).child(
                                    div()
                                        .text_size(text::XS)
                                        .text_color(theme.text_faint)
                                        .child(note),
                                )
                            }),
                    ),
            )
    }
}

/// The context chip (A22): a quiet pill at the end of the header.
pub fn context_chip_element(context: SharedString, theme: &Theme) -> impl IntoElement {
    div()
        .id("picker-context")
        .role(gpui::Role::Label)
        .aria_label(format!("For {context}"))
        .flex_none()
        .max_w(px(200.))
        .h(px(22.))
        .px(space::S2)
        .flex()
        .items_center()
        .rounded(crate::theme::radius::FULL)
        .bg(theme.surface_hover)
        .text_size(text::XS)
        .text_color(theme.text_muted)
        .child(div().min_w_0().truncate().child(context))
}

/// Draw `content` near the top of the window over a scrim, above the panes
/// and below toasts. A click on the scrim calls `on_dismiss`. Render the
/// result as a child of the hosting pane's root element.
pub fn window_layer(
    content: impl IntoElement,
    on_dismiss: impl Fn(&mut Window, &mut App) + 'static,
    window: &Window,
    cx: &App,
) -> AnyElement {
    let theme = Theme::get(cx);
    let viewport = window.viewport_size();
    deferred(
        anchored().position(point(px(0.), px(0.))).child(
            div()
                .w(viewport.width)
                .h(viewport.height)
                .flex()
                .flex_col()
                .items_center()
                .overflow_hidden()
                .px(crate::ui::components::modal::MODAL_MARGIN)
                .pb(crate::ui::components::modal::MODAL_MARGIN)
                .pt(crate::ui::components::modal::modal_top_inset(
                    viewport.height,
                ))
                .bg(theme.scrim)
                .occlude()
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    on_dismiss(window, cx);
                })
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .max_h_full()
                        .min_h_0()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(content),
                ),
        ),
    )
    .priority(1)
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items(titles: &[(&str, &str)]) -> Vec<PickerItem> {
        titles
            .iter()
            .map(|(title, detail)| PickerItem::new(*title, *detail))
            .collect()
    }

    #[test]
    fn filter_ranks_prefix_then_word_start_then_substring() {
        let items = items(&[
            ("Receipts", "Work"),
            ("Projects/Travel", "Work"),
            ("Travel", "Shared"),
            ("Extravagant", "Personal"),
        ]);
        let titles = |query: &str| -> Vec<String> {
            filter_items(&items, query)
                .into_iter()
                .map(|ix| items[ix].title.to_string())
                .collect()
        };
        assert_eq!(titles("").len(), 4);
        assert_eq!(
            titles("tra"),
            vec!["Travel", "Projects/Travel", "Extravagant"]
        );
        // The detail column is searchable, and every word must match.
        assert_eq!(titles("work"), vec!["Receipts", "Projects/Travel"]);
        assert_eq!(titles("travel shared"), vec!["Travel"]);
        assert_eq!(titles("TRAVEL  work"), vec!["Projects/Travel"]);
        assert!(titles("zzz").is_empty());
    }
}
