//! Searchable font picker modal for Settings > General > Appearance (both
//! global UI/monospace font overrides and custom theme font choices).
//!
//! Lists a "Default" option at the top, followed by recommended fonts installed
//! on this Mac, followed by every installed font family from GPUI's text
//! system. Each row renders its label and specimen (`Aa 123`) in that font's
//! own family so you can preview fonts live before choosing.

use crate::keymap::{Cancel, SelectNext, SelectPrev};
use crate::theme::{RECOMMENDED_MONO_FONTS, RECOMMENDED_UI_FONTS, Theme, space, text};
use crate::ui::a11y::Accessible as _;
use crate::ui::components::{Icon, IconName, KeyHint, ListRow, ModalFrame, scroll};
use crate::ui::text_input::{TextField, TextInput, TextInputEvent};
use gpui::{
    AnyElement, App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    FontWeight, Role, ScrollStrategy, SharedString, Subscription, UniformListScrollHandle, Window,
    div, prelude::*, px, uniform_list,
};
use std::collections::BTreeSet;

/// Key context of the font picker.
pub const CONTEXT: &str = "RomailFontPicker";

const ROW_HEIGHT: f32 = 30.;
const MAX_VISIBLE_ROWS: usize = 12;

/// Which font slot the picker is choosing for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontRole {
    Ui,
    Mono,
}

impl FontRole {
    pub fn title(self) -> &'static str {
        match self {
            FontRole::Ui => "Choose UI font",
            FontRole::Mono => "Choose monospace font",
        }
    }

    fn recommended(self) -> &'static [&'static str] {
        match self {
            FontRole::Ui => &RECOMMENDED_UI_FONTS,
            FontRole::Mono => &RECOMMENDED_MONO_FONTS,
        }
    }

    fn specimen(self) -> &'static str {
        match self {
            FontRole::Ui => "Aa Bb 123",
            FontRole::Mono => "01 -> fn()",
        }
    }
}

/// What the user chose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FontChoice {
    /// Reset to the theme or macOS default.
    Default,
    /// Explicit font family name.
    Family(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FontPickerEvent {
    Chosen(FontChoice),
}

#[derive(Clone, Debug)]
enum Line {
    Header(&'static str),
    Entry {
        title: String,
        choice: FontChoice,
        family: Option<SharedString>,
        current: bool,
    },
}

impl Line {
    fn is_choosable(&self) -> bool {
        matches!(self, Line::Entry { .. })
    }
}

pub struct FontPicker {
    role: FontRole,
    default_label: String,
    current: Option<String>,
    recommended: Vec<String>,
    installed: Vec<String>,
    input: Entity<TextInput>,
    lines: Vec<Line>,
    selected: usize,
    scroll: UniformListScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<FontPickerEvent> for FontPicker {}
impl EventEmitter<DismissEvent> for FontPicker {}

impl Focusable for FontPicker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl FontPicker {
    pub fn new(
        role: FontRole,
        default_label: impl Into<String>,
        current: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut all_set: BTreeSet<String> = cx
            .text_system()
            .all_font_names()
            .into_iter()
            .filter(|name| !name.starts_with('.') && !name.trim().is_empty())
            .collect();
        // Always include the recommended names that are installed (and in
        // headless test contexts where `all_font_names()` is empty, offer the
        // recommended list so tests and keyboards still have real options).
        let empty_system = all_set.is_empty();
        let mut recommended = Vec::new();
        for &name in role.recommended() {
            if empty_system || all_set.contains(name) {
                recommended.push(name.to_owned());
                all_set.remove(name);
            }
        }
        if let Some(ref cur) = current
            && !recommended.iter().any(|r| r == cur)
        {
            all_set.insert(cur.clone());
        }
        let installed: Vec<String> = all_set.into_iter().collect();

        let input = cx.new(|cx| {
            TextInput::single_line(window, cx).placeholder("Filter installed fonts by name…")
        });
        let subscription = cx.subscribe_in(&input, window, Self::on_input_event);

        let mut this = Self {
            role,
            default_label: default_label.into(),
            current,
            recommended,
            installed,
            input,
            lines: Vec::new(),
            selected: 0,
            scroll: UniformListScrollHandle::new(),
            _subscriptions: vec![subscription],
        };
        this.rebuild("");
        // Start with the currently active font highlighted.
        if let Some(at) = this
            .lines
            .iter()
            .position(|l| matches!(l, Line::Entry { current: true, .. }))
        {
            this.selected = at;
        }
        this.reveal_selected(ScrollStrategy::Center);
        this
    }

    pub fn selected_choice(&self) -> Option<FontChoice> {
        match self.lines.get(self.selected)? {
            Line::Entry { choice, .. } => Some(choice.clone()),
            Line::Header(_) => None,
        }
    }

    fn rebuild(&mut self, query: &str) {
        let needle = query.trim().to_ascii_lowercase();
        let matches = |name: &str| -> bool {
            needle.is_empty() || name.to_ascii_lowercase().contains(&needle)
        };
        let mut lines = Vec::new();
        if matches(&self.default_label) || matches("default") || matches("system") {
            lines.push(Line::Entry {
                title: self.default_label.clone(),
                choice: FontChoice::Default,
                family: None,
                current: self.current.is_none(),
            });
        }
        let rec: Vec<&String> = self
            .recommended
            .iter()
            .filter(|name| matches(name))
            .collect();
        if !rec.is_empty() {
            lines.push(Line::Header("Recommended"));
            for name in rec {
                lines.push(Line::Entry {
                    title: name.clone(),
                    choice: FontChoice::Family(name.clone()),
                    family: Some(SharedString::from(name.clone())),
                    current: self.current.as_deref() == Some(name.as_str()),
                });
            }
        }
        let rest: Vec<&String> = self
            .installed
            .iter()
            .filter(|name| matches(name))
            .collect();
        if !rest.is_empty() {
            lines.push(Line::Header("Installed on this Mac"));
            for name in rest {
                lines.push(Line::Entry {
                    title: name.clone(),
                    choice: FontChoice::Family(name.clone()),
                    family: Some(SharedString::from(name.clone())),
                    current: self.current.as_deref() == Some(name.as_str()),
                });
            }
        }
        // If the user typed an exact font name not in the list, still let them apply it.
        let trimmed = query.trim();
        if !trimmed.is_empty()
            && !lines.iter().any(|l| match l {
                Line::Entry { title, .. } => title.eq_ignore_ascii_case(trimmed),
                Line::Header(_) => false,
            })
        {
            lines.push(Line::Header("Custom"));
            lines.push(Line::Entry {
                title: format!("Use \"{trimmed}\""),
                choice: FontChoice::Family(trimmed.to_owned()),
                family: Some(SharedString::from(trimmed.to_owned())),
                current: false,
            });
        }
        self.lines = lines;
        self.selected = self
            .lines
            .iter()
            .position(Line::is_choosable)
            .unwrap_or(0);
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
                self.rebuild(&query);
                self.reveal_selected(ScrollStrategy::Nearest);
                cx.notify();
            }
            TextInputEvent::Submitted => self.choose(cx),
            _ => {}
        }
    }

    fn reveal_selected(&self, strategy: ScrollStrategy) {
        let at = match self.selected.checked_sub(1) {
            Some(above) if matches!(self.lines.get(above), Some(Line::Header(_))) => above,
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
        cx.notify();
    }

    fn choose(&mut self, cx: &mut Context<Self>) {
        let Some(choice) = self.selected_choice() else {
            return;
        };
        cx.emit(FontPickerEvent::Chosen(choice));
        cx.emit(DismissEvent);
    }

    fn render_line(&self, line: usize, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        match &self.lines[line] {
            Line::Header(name) => div()
                .h(px(ROW_HEIGHT))
                .flex()
                .items_end()
                .px(space::S2)
                .pb(space::S1)
                .text_size(text::XS)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text_faint)
                .child(name.to_uppercase())
                .into_any_element(),
            Line::Entry {
                title,
                choice,
                family,
                current,
            } => {
                let selected = line == self.selected;
                let choice = choice.clone();
                let preview_family = family.clone().unwrap_or_else(|| match self.role {
                    FontRole::Ui => SharedString::from(".SystemUIFont"),
                    FontRole::Mono => SharedString::from("Menlo"),
                });
                let specimen = self.role.specimen();
                let leading = if *current {
                    Icon::new(IconName::Check)
                        .size(px(12.))
                        .color(theme.accent)
                        .into_any_element()
                } else {
                    div().w(px(12.)).into_any_element()
                };
                div()
                    .w_full()
                    .h(px(ROW_HEIGHT))
                    .flex()
                    .items_center()
                    .child(
                        div().w_full().child(
                            ListRow::new(("font-row", line))
                                .selected(selected)
                                .label(title.clone())
                                .leading(leading)
                                .trailing(
                                    div()
                                        .flex_none()
                                        .font_family(preview_family.clone())
                                        .text_size(text::SM)
                                        .text_color(theme.text_muted)
                                        .child(specimen),
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.selected = line;
                                    cx.emit(FontPickerEvent::Chosen(choice.clone()));
                                    cx.emit(DismissEvent);
                                }))
                                .child(
                                    div()
                                        .font_family(preview_family)
                                        .truncate()
                                        .child(title.clone()),
                                ),
                        ),
                    )
                    .into_any_element()
            }
        }
    }
}

impl Render for FontPicker {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let count = self.lines.len();
        let height = px((count.clamp(1, MAX_VISIBLE_ROWS) as f32) * ROW_HEIGHT);
        let entity = cx.entity().clone();
        let body = if count == 0 {
            div()
                .h(px(ROW_HEIGHT * 2.))
                .flex()
                .items_center()
                .justify_center()
                .text_size(text::SM)
                .text_color(theme.text_faint)
                .child("No matching fonts")
                .into_any_element()
        } else {
            let scroll = self.scroll.clone();
            div()
                .relative()
                .h(height)
                .child(
                    uniform_list(
                        "font-picker-list",
                        count,
                        move |range, _window, cx| {
                            let theme = Theme::get(cx).clone();
                            entity.update(cx, |this, cx| {
                                range
                                    .map(|ix| this.render_line(ix, &theme, cx))
                                    .collect::<Vec<_>>()
                            })
                        },
                    )
                    .size_full()
                    .track_scroll(&scroll),
                )
                .child(scroll::scrollbar(&self.scroll.0.borrow().base_handle, cx))
                .into_any_element()
        };

        let hint = |keys: &str, label: &str| {
            div()
                .flex()
                .items_center()
                .gap(space::S1)
                .child(KeyHint::keys(keys).subtle())
                .child(label.to_owned())
        };

        div()
            .a11y("font-picker", Role::Dialog, self.role.title())
            .key_context("RomailFontPicker Modal")
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.move_selection(1, cx)))
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.move_selection(-1, cx)))
            .on_action(cx.listener(|_, _: &Cancel, _, cx| cx.emit(DismissEvent)))
            .child(
                ModalFrame::new()
                    .title(self.role.title())
                    .width(px(460.))
                    .flush()
                    .child(
                        div()
                            .p(space::S2)
                            .border_b_1()
                            .border_color(theme.border_subtle)
                            .child(TextField::new(&self.input)),
                    )
                    .child(div().px(space::S1).py(space::S1).child(body))
                    .footer(
                        div()
                            .flex()
                            .flex_1()
                            .items_center()
                            .gap(space::S3)
                            .text_size(text::XS)
                            .text_color(theme.text_faint)
                            .child(hint("↑↓", "move"))
                            .child(hint("enter", "choose"))
                            .child(hint("escape", "close")),
                    ),
            )
    }
}
