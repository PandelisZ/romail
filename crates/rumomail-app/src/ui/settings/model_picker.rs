//! The model picker of Settings > Assistant.
//!
//! A searchable list of every model Roder offers, grouped by provider
//! (signed-in providers first, marked), with Roder's default pinned at the
//! top and a custom reference row at the end. It looks and behaves like the
//! app's other pickers ([`crate::ui::thread_list::picker`]): type to filter
//! (name, id or provider; letters in order also match), `up`/`down` move
//! over the choosable rows, `enter` chooses, `escape` closes, and every row
//! can be clicked. The list is a `uniform_list`, so only the visible rows
//! are built: hundreds of OpenRouter models stay smooth.
//!
//! The data is [`super::assistant::ModelMenu`]; the owner (Settings) reacts
//! to [`ModelPickerEvent`] and replaces the menu when Roder's answer comes
//! in ([`ModelPicker::set_menu`]).

use super::assistant::{Choice, MenuLine, ModelMenu, filter_menu};
use crate::keymap::{Cancel, SelectNext, SelectPrev};
use crate::theme::{Theme, space, text};
use crate::ui::a11y::Accessible as _;
use crate::ui::components::{Icon, IconName, KeyHint, ListRow, ModalFrame, scroll};
use crate::ui::text_input::{TextField, TextInput, TextInputEvent};
use gpui::{
    AnyElement, App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    FontWeight, Role, ScrollStrategy, SharedString, Subscription, UniformListScrollHandle, Window,
    div, prelude::*, px, uniform_list,
};

/// Key context of the model picker.
pub const CONTEXT: &str = "RumoMailModelPicker";

const ROW_HEIGHT: f32 = 30.;
/// The most rows shown before the list scrolls.
const MAX_VISIBLE_ROWS: usize = 12;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelPickerEvent {
    Chosen(Choice),
}

pub struct ModelPicker {
    input: Entity<TextInput>,
    menu: ModelMenu,
    lines: Vec<MenuLine>,
    /// The highlighted line (never a header).
    selected: usize,
    scroll: UniformListScrollHandle,
    /// Roder is being asked; the list may still grow.
    loading: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ModelPickerEvent> for ModelPicker {}
impl EventEmitter<DismissEvent> for ModelPicker {}

impl Focusable for ModelPicker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl ModelPicker {
    pub fn new(
        menu: ModelMenu,
        loading: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            TextInput::single_line(window, cx).placeholder("Search models by name, id or provider")
        });
        let subscription = cx.subscribe_in(&input, window, Self::on_input_event);
        let (lines, selected) = filter_menu(&menu, "");
        let this = Self {
            input,
            menu,
            lines,
            selected,
            scroll: UniformListScrollHandle::new(),
            loading,
            _subscriptions: vec![subscription],
        };
        this.reveal_selected(ScrollStrategy::Center);
        this
    }

    /// Replace the rows (Roder answered). The filter text is kept and the
    /// highlight stays on the same choice when it is still listed.
    pub fn set_menu(&mut self, menu: ModelMenu, loading: bool, cx: &mut Context<Self>) {
        let current = self.selected_choice();
        self.menu = menu;
        self.loading = loading;
        let query = self.query(cx);
        let (lines, first) = filter_menu(&self.menu, &query);
        self.lines = lines;
        self.selected = current
            .and_then(|choice| {
                (0..self.lines.len()).find(|at| self.choice_at(*at) == Some(choice.clone()))
            })
            .unwrap_or(first);
        self.reveal_selected(ScrollStrategy::Nearest);
        cx.notify();
    }

    /// The text in the filter field.
    pub fn query(&self, cx: &App) -> String {
        self.input.read(cx).text().to_owned()
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    /// The lines as shown: provider headers as `# Name`, rows by title
    /// (tests and diagnostics).
    pub fn visible_lines(&self) -> Vec<String> {
        (0..self.lines.len())
            .map(|at| self.line_title(at))
            .collect()
    }

    /// The highlighted row's title.
    pub fn selected_title(&self) -> String {
        self.line_title(self.selected)
    }

    /// What `enter` would choose.
    pub fn selected_choice(&self) -> Option<Choice> {
        self.choice_at(self.selected)
    }

    fn choice_at(&self, line: usize) -> Option<Choice> {
        match self.lines.get(line)? {
            MenuLine::Header(_) => None,
            MenuLine::Entry(at) => Some(self.menu.entries[*at].choice.clone()),
            MenuLine::Custom(choice) => Some(choice.clone()),
        }
    }

    fn line_title(&self, line: usize) -> String {
        match self.lines.get(line) {
            Some(MenuLine::Header(group)) => format!("# {}", self.menu.groups[*group].name),
            Some(MenuLine::Entry(at)) => self.menu.entries[*at].title.clone(),
            Some(MenuLine::Custom(choice)) => custom_title(choice),
            None => String::new(),
        }
    }

    fn on_input_event(
        &mut self,
        input: &Entity<TextInput>,
        event: &TextInputEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TextInputEvent::Changed => {
                let query = input.read(cx).text().to_owned();
                let (lines, first) = filter_menu(&self.menu, &query);
                self.lines = lines;
                self.selected = first;
                self.reveal_selected(ScrollStrategy::Nearest);
                cx.notify();
            }
            TextInputEvent::Submitted => self.choose(cx),
            _ => {}
        }
    }

    fn reveal_selected(&self, strategy: ScrollStrategy) {
        // Keep a provider's header in view above its first model.
        let at = match self.selected.checked_sub(1) {
            Some(above) if matches!(self.lines.get(above), Some(MenuLine::Header(_))) => above,
            _ => self.selected,
        };
        self.scroll.scroll_to_item(at, strategy);
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let choosable: Vec<usize> = (0..self.lines.len())
            .filter(|at| self.lines[*at].is_choosable())
            .collect();
        if choosable.is_empty() {
            return;
        }
        let at = choosable
            .iter()
            .position(|line| *line == self.selected)
            .unwrap_or(0) as isize;
        let next = (at + delta).rem_euclid(choosable.len() as isize) as usize;
        self.selected = choosable[next];
        self.reveal_selected(ScrollStrategy::Nearest);
        // Keyboard focus stays in the text field; say where the cursor is.
        crate::ui::a11y::announce(self.spoken_line(self.selected), cx);
        cx.notify();
    }

    fn choose(&mut self, cx: &mut Context<Self>) {
        let Some(choice) = self.selected_choice() else {
            return;
        };
        cx.emit(ModelPickerEvent::Chosen(choice));
        cx.emit(DismissEvent);
    }

    /// A row as a screen reader says it.
    fn spoken_line(&self, line: usize) -> SharedString {
        match self.lines.get(line) {
            Some(MenuLine::Entry(at)) => {
                let entry = &self.menu.entries[*at];
                let mut parts = vec![entry.title.clone()];
                if let Some(group) = entry.group.and_then(|g| self.menu.groups.get(g)) {
                    parts.push(group.name.clone());
                    if group.signed_in == Some(true) {
                        parts.push("signed in".into());
                    }
                }
                if !entry.id.is_empty() && entry.id != entry.title {
                    parts.push(entry.id.clone());
                }
                if let Some(context) = &entry.context {
                    parts.push(format!("{context} context"));
                }
                if entry.reasoning {
                    parts.push("reasoning".into());
                }
                if entry.current {
                    parts.push("current".into());
                }
                parts.join(", ").into()
            }
            Some(MenuLine::Custom(choice)) => custom_title(choice).into(),
            Some(MenuLine::Header(group)) => self.menu.groups[*group].name.clone().into(),
            None => SharedString::default(),
        }
    }

    fn render_line(&self, line: usize, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let choosable = self.lines.iter().filter(|l| l.is_choosable()).count();
        let position = self.lines[..line]
            .iter()
            .filter(|l| l.is_choosable())
            .count()
            + 1;
        match &self.lines[line] {
            MenuLine::Header(group) => {
                let group = &self.menu.groups[*group];
                div()
                    .a11y_heading(("model-group", line), 3, group.name.clone())
                    .h(px(ROW_HEIGHT))
                    .flex()
                    .items_end()
                    .gap(space::S2)
                    .px(space::S2)
                    .pb(space::S1)
                    .text_size(text::XS)
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_faint)
                            .child(group.name.to_uppercase()),
                    )
                    .map(|el| match group.signed_in {
                        Some(true) => el.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(3.))
                                .text_color(theme.success)
                                .child(
                                    Icon::new(IconName::Check)
                                        .size(px(10.))
                                        .color(theme.success),
                                )
                                .child("Signed in"),
                        ),
                        Some(false) => {
                            el.child(div().text_color(theme.text_faint).child("Not signed in"))
                        }
                        None => el,
                    })
                    .into_any_element()
            }
            MenuLine::Entry(at) => {
                let entry = &self.menu.entries[*at];
                let pinned = entry.group.is_none();
                ListRow::new(("model-row", line))
                    .selected(line == self.selected)
                    .label(self.spoken_line(line))
                    .position(position, choosable)
                    .height(px(ROW_HEIGHT))
                    .leading(
                        div()
                            .w(px(14.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(entry.current, |el| {
                                el.child(
                                    Icon::new(IconName::Check).size(px(13.)).color(theme.accent),
                                )
                            }),
                    )
                    .when(pinned, |el| {
                        el.child(
                            Icon::new(IconName::Sparkles)
                                .size(px(12.))
                                .color(theme.text_faint),
                        )
                    })
                    .child(
                        div()
                            .flex_none()
                            .max_w(px(300.))
                            .truncate()
                            .child(entry.title.clone()),
                    )
                    .when(!entry.id.is_empty() && entry.id != entry.title, |el| {
                        el.child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(text::XS)
                                .text_color(theme.text_faint)
                                .child(entry.id.clone()),
                        )
                    })
                    .trailing(
                        div()
                            .flex()
                            .items_center()
                            .gap(space::S2)
                            .text_size(text::XS)
                            .text_color(theme.text_faint)
                            .when(entry.reasoning, |el| {
                                el.child(
                                    div()
                                        .px(px(5.))
                                        .rounded(crate::theme::radius::FULL)
                                        .bg(theme.surface_hover)
                                        .child("reasoning"),
                                )
                            })
                            .when_some(entry.context.clone(), |el, context| {
                                el.child(div().min_w(px(32.)).flex().justify_end().child(context))
                            }),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selected = line;
                        this.choose(cx);
                    }))
                    .into_any_element()
            }
            MenuLine::Custom(choice) => ListRow::new(("model-row", line))
                .selected(line == self.selected)
                .label(self.spoken_line(line))
                .position(position, choosable)
                .height(px(ROW_HEIGHT))
                .leading(
                    div()
                        .w(px(14.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            Icon::new(IconName::Plus)
                                .size(px(12.))
                                .color(theme.text_faint),
                        ),
                )
                .child(div().min_w_0().truncate().child(custom_title(choice)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.selected = line;
                    this.choose(cx);
                }))
                .into_any_element(),
        }
    }
}

/// The custom row's text.
fn custom_title(choice: &Choice) -> String {
    match choice {
        Choice::Custom(text) => format!("Use “{text}” as the model reference"),
        _ => "Use a custom model reference…".to_owned(),
    }
}

impl Render for ModelPicker {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let height = ROW_HEIGHT * self.lines.len().clamp(1, MAX_VISIBLE_ROWS) as f32;
        let models = self.menu.entries.len().saturating_sub(1);
        let note: SharedString = if self.loading {
            "Asking Roder…".into()
        } else {
            format!(
                "{models} model{} · {} provider{}",
                if models == 1 { "" } else { "s" },
                self.menu.groups.len(),
                if self.menu.groups.len() == 1 { "" } else { "s" }
            )
            .into()
        };
        let hint = |keys: &str, label: &'static str| {
            div()
                .flex()
                .items_center()
                .gap(space::S1)
                .text_size(text::XS)
                .text_color(theme.text_faint)
                .child(KeyHint::keys(keys).subtle())
                .child(label)
        };
        let count = self.lines.len();
        div()
            .key_context(CONTEXT)
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.move_selection(1, cx)))
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.move_selection(-1, cx)))
            .on_action(cx.listener(|_, _: &Cancel, _, cx| cx.emit(DismissEvent)))
            .child(
                ModalFrame::new()
                    .label("Choose the assistant's model")
                    .width(px(620.))
                    .max_height(px(520.))
                    .flush()
                    .header(
                        div()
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
                            .child(crate::ui::thread_list::picker::context_chip_element(
                                "Assistant model".into(),
                                &theme,
                            )),
                    )
                    .child(
                        div()
                            .id("model-choices")
                            .role(Role::ListBox)
                            .aria_label("Models")
                            .relative()
                            .h(px(height + 8.))
                            .max_h_full()
                            .min_h_0()
                            .py(space::S1)
                            .pl(space::S1)
                            .pr(space::S3)
                            .child(
                                uniform_list(
                                    "model-rows",
                                    count,
                                    cx.processor(
                                        move |this, range: std::ops::Range<usize>, _, cx| {
                                            let theme = Theme::get(cx).clone();
                                            range
                                                .map(|line| this.render_line(line, &theme, cx))
                                                .collect::<Vec<_>>()
                                        },
                                    ),
                                )
                                .track_scroll(&self.scroll)
                                .size_full(),
                            )
                            .child(scroll::scrollbar(&self.scroll.0.borrow().base_handle, cx)),
                    )
                    .footer(
                        div()
                            .flex()
                            .flex_1()
                            .items_center()
                            .gap(space::S4)
                            // "↑↓ move": a pair of keys reads as one hint.
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(space::S1)
                                    .text_size(text::XS)
                                    .text_color(theme.text_faint)
                                    .child(KeyHint::new("↑↓".to_owned()).subtle())
                                    .child("move"),
                            )
                            .child(hint("enter", "choose"))
                            .child(hint("escape", "close"))
                            .child(div().flex_1())
                            .child(
                                div()
                                    .text_size(text::XS)
                                    .text_color(theme.text_faint)
                                    .child(crate::ui::a11y::text("model-picker-note", note)),
                            ),
                    ),
            )
    }
}
