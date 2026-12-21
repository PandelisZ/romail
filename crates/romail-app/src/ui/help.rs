//! Keyboard shortcut reference (`?`). Owner: keymap agent.
//!
//! The overlay is generated, never written by hand:
//!
//! * the sections of [`keymap::default_shortcuts`], the very table the
//!   bindings are registered from, with alias keys folded into the row of
//!   the shortcut they duplicate (`j` and `↓`);
//! * the commands that exist only in the command palette
//!   ([`keymap::palette_commands`]);
//! * the overlay-local bindings of search, the AI panel and the AI strip in
//!   the composer ([`local::local_shortcuts`]);
//! * the text-editing keys, read from [`text_input::key_bindings`] and named
//!   after their actions.
//!
//! Type to filter (by what a shortcut does, its section, or its keys);
//! `up`/`down` and `pageup`/`pagedown` scroll; `escape` closes.
//!
//! Entry points: [`HelpOverlay::new`], [`build_sections`], [`filter_sections`].

pub mod local;
pub mod menu;
pub mod shortcut_keys;

use crate::keymap::{self, Section, SelectNext, SelectPrev, display_keys};
use crate::theme::{Theme, space, text};
use crate::ui::a11y::Accessible as _;
use crate::ui::components::scroll::scroll_by;
use crate::ui::components::{IconName, ModalFrame, ScrollArea};
use crate::ui::text_input::{self, TextField, TextInput, TextInputEvent};
use gpui::{
    Action as _, App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    FontWeight, KeyDownEvent, ScrollHandle, Subscription, Window, div, prelude::*, px,
};

const SECTIONS: [Section; 7] = [
    Section::Navigation,
    Section::Actions,
    Section::Compose,
    Section::Labels,
    Section::Ai,
    Section::Integrations,
    Section::Application,
];

/// Keys shown per row; further alternatives are left out.
const MAX_KEYS_PER_ROW: usize = 3;

/// One line of the reference.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelpRow {
    pub title: String,
    /// Display forms (`⌘K`, `g i`); alternatives for the same thing.
    pub keys: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelpSection {
    pub title: String,
    pub rows: Vec<HelpRow>,
}

/// `text_input::SelectWordLeft` -> `Select word left`.
fn humanize_action(name: &str) -> String {
    let short = name.rsplit("::").next().unwrap_or(name);
    let mut out = String::with_capacity(short.len() + 4);
    for (index, c) in short.chars().enumerate() {
        if c.is_uppercase() && index > 0 {
            out.push(' ');
            out.extend(c.to_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

fn push_key(row: &mut HelpRow, key: String) {
    if !row.keys.contains(&key) && row.keys.len() < MAX_KEYS_PER_ROW {
        row.keys.push(key);
    }
}

/// The whole reference, generated from the registered bindings.
pub fn build_sections() -> Vec<HelpSection> {
    // The keymap in effect: the user's own keys where they changed them.
    let shortcuts = keymap::effective_shortcuts();
    let mut sections: Vec<HelpSection> = Vec::new();
    // Actions the user left without a key: listed with the palette-only
    // commands, since that is where they are found now.
    let mut unbound: Vec<&'static str> = Vec::new();

    for section in SECTIONS {
        // (row, action name) so aliases can find the row they duplicate.
        let mut rows: Vec<(HelpRow, &'static str)> = Vec::new();
        // Primaries first, so an alias bound before its primary (`cmd-0`
        // before `cmd-1`) still joins its row.
        let mut in_section: Vec<&keymap::EffectiveShortcut> =
            shortcuts.iter().filter(|s| s.section == section).collect();
        in_section.sort_by_key(|s| s.alias);
        for shortcut in in_section {
            let name = shortcut.action;
            if shortcut.keys.is_empty() {
                unbound.push(shortcut.title);
                continue;
            }
            let existing = rows
                .iter_mut()
                .find(|(row, action)| *action == name && row.title == shortcut.title);
            match existing {
                Some((row, _)) => push_key(row, shortcut.display_keys()),
                None if shortcut.alias => {
                    // An alias whose title matches nothing listed (the
                    // per-account `cmd-3`…`cmd-9`) is covered by its
                    // primary row's title and stays hidden.
                }
                None => rows.push((
                    HelpRow {
                        title: shortcut.title.to_owned(),
                        keys: vec![if name
                            == gpui::Action::name(&keymap::SwitchAccount { index: 0 })
                        {
                            // One row for `cmd-2`…`cmd-9`.
                            keymap::switch_account_range()
                        } else {
                            shortcut.display_keys()
                        }],
                    },
                    name,
                )),
            }
        }
        if !rows.is_empty() {
            sections.push(HelpSection {
                title: section.title().to_owned(),
                rows: rows.into_iter().map(|(row, _)| row).collect(),
            });
        }
    }

    for group in [
        local::GROUP_SEARCH,
        local::GROUP_PALETTE,
        local::GROUP_AI_PANEL,
        local::GROUP_AI_COMPOSER,
        local::GROUP_QUICK_PROMPT,
    ] {
        let rows: Vec<HelpRow> = local::local_shortcuts()
            .into_iter()
            .filter(|shortcut| shortcut.group == group)
            .map(|shortcut| HelpRow {
                title: shortcut.title.to_owned(),
                keys: vec![display_keys(shortcut.keys)],
            })
            .collect();
        if !rows.is_empty() {
            sections.push(HelpSection {
                title: group.to_owned(),
                rows,
            });
        }
    }

    let palette_key = keymap::display_keys_for(keymap::ToggleCommandPalette.name())
        .unwrap_or_else(|| display_keys("cmd-k"));
    let palette_rows: Vec<HelpRow> = unbound
        .into_iter()
        .chain(
            keymap::palette_commands()
                .iter()
                .map(|command| command.title),
        )
        .map(|title| HelpRow {
            title: title.to_owned(),
            keys: vec![format!("{palette_key} …")],
        })
        .collect();
    if !palette_rows.is_empty() {
        sections.push(HelpSection {
            title: "Command palette only".to_owned(),
            rows: palette_rows,
        });
    }

    let mut editing: Vec<(HelpRow, &'static str)> = Vec::new();
    for binding in text_input::key_bindings() {
        let name = binding.action().name();
        let keys = binding
            .keystrokes()
            .iter()
            .map(|keystroke| keystroke.unparse(gpui::OperatingSystem::Mac))
            .collect::<Vec<_>>()
            .join(" ");
        let key = display_keys(&keys);
        match editing.iter_mut().find(|(_, action)| *action == name) {
            Some((row, _)) => push_key(row, key),
            None => editing.push((
                HelpRow {
                    title: humanize_action(name),
                    keys: vec![key],
                },
                name,
            )),
        }
    }
    if !editing.is_empty() {
        sections.push(HelpSection {
            title: "Text editing".to_owned(),
            rows: editing.into_iter().map(|(row, _)| row).collect(),
        });
    }
    sections
}

/// Rows matching every word of `query` (in the title, the section title or
/// the keys, case-insensitively). Sections left without rows are dropped.
pub fn filter_sections(sections: &[HelpSection], query: &str) -> Vec<HelpSection> {
    let words: Vec<String> = query
        .split_whitespace()
        .map(|word| word.to_lowercase())
        .collect();
    if words.is_empty() {
        return sections.to_vec();
    }
    sections
        .iter()
        .filter_map(|section| {
            let section_title = section.title.to_lowercase();
            let rows: Vec<HelpRow> = section
                .rows
                .iter()
                .filter(|row| {
                    let haystack = format!(
                        "{} {} {}",
                        row.title.to_lowercase(),
                        section_title,
                        row.keys.join(" ").to_lowercase()
                    );
                    words.iter().all(|word| haystack.contains(word))
                })
                .cloned()
                .collect();
            (!rows.is_empty()).then(|| HelpSection {
                title: section.title.clone(),
                rows,
            })
        })
        .collect()
}

/// Split sections into two columns of similar height, keeping their order.
fn split_columns(sections: Vec<HelpSection>) -> (Vec<HelpSection>, Vec<HelpSection>) {
    // A heading takes about as much room as two rows.
    let weight = |section: &HelpSection| section.rows.len() + 2;
    let total: usize = sections.iter().map(weight).sum();
    let mut left = Vec::new();
    let mut right = Vec::new();
    let mut used = 0;
    for section in sections {
        let size = weight(&section);
        if right.is_empty() && (used == 0 || used + size / 2 <= total / 2) {
            used += size;
            left.push(section);
        } else {
            right.push(section);
        }
    }
    (left, right)
}

pub struct HelpOverlay {
    input: Entity<TextInput>,
    sections: Vec<HelpSection>,
    visible: Vec<HelpSection>,
    scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DismissEvent> for HelpOverlay {}

impl Focusable for HelpOverlay {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl HelpOverlay {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input =
            cx.new(|cx| TextInput::single_line(window, cx).placeholder("Filter shortcuts…"));
        let subscription = cx.subscribe_in(
            &input,
            window,
            |this, input, event: &TextInputEvent, _window, cx| {
                if matches!(event, TextInputEvent::Changed) {
                    this.visible = filter_sections(&this.sections, input.read(cx).text());
                    this.scroll.set_offset(gpui::point(px(0.), px(0.)));
                    cx.notify();
                }
            },
        );
        let sections = build_sections();
        Self {
            input,
            visible: sections.clone(),
            sections,
            scroll: ScrollHandle::new(),
            _subscriptions: vec![subscription],
        }
    }

    /// The sections currently shown (after filtering).
    pub fn visible_sections(&self) -> &[HelpSection] {
        &self.visible
    }

    pub fn input(&self) -> &Entity<TextInput> {
        &self.input
    }

    fn scroll(&mut self, delta: f32, cx: &mut Context<Self>) {
        scroll_by(&self.scroll, px(delta));
        cx.notify();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        match event.keystroke.key.as_str() {
            "pagedown" => self.scroll(360., cx),
            "pageup" => self.scroll(-360., cx),
            _ => {}
        }
    }
}

impl Render for HelpOverlay {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let count: usize = self.visible.iter().map(|section| section.rows.len()).sum();
        let column = |sections: Vec<HelpSection>| {
            let theme = theme.clone();
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .children(sections.into_iter().map(move |section| {
                    let muted = theme.text_muted;
                    let section_title = section.title.clone();
                    div()
                        .a11y(
                            gpui::ElementId::Name(format!("help-{}", section.title).into()),
                            gpui::Role::List,
                            section.title.clone(),
                        )
                        .flex()
                        .flex_col()
                        .flex_none()
                        .pb(space::S4)
                        .child(
                            div()
                                .a11y_heading("help-section", 2, section_title)
                                .pb(space::S1)
                                .text_size(text::XS)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.text_faint)
                                .child(section.title.to_uppercase()),
                        )
                        .children(section.rows.into_iter().enumerate().map(move |(n, row)| {
                            div()
                                .a11y(
                                    ("help-row", n),
                                    gpui::Role::ListItem,
                                    if row.keys.is_empty() {
                                        format!("{}, no shortcut", row.title)
                                    } else {
                                        format!("{}, {}", row.title, row.keys.join(" or "))
                                    },
                                )
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(space::S3)
                                .h(px(26.))
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_color(muted)
                                        .child(row.title),
                                )
                                // A23: one cap per chord, "then" between
                                // the steps of a sequence, "or" between
                                // alternatives.
                                .child(shortcut_keys::ShortcutKeys::display(&row.keys))
                        }))
                }))
        };
        let (left, right) = split_columns(self.visible.clone());
        div()
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.scroll(60., cx)))
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.scroll(-60., cx)))
            .on_key_down(cx.listener(Self::on_key_down))
            .child(
                ModalFrame::new()
                    .label("Keyboard shortcuts")
                    .width(px(780.))
                    .max_height(px(620.))
                    .flush()
                    .header(
                        div()
                            .flex()
                            .items_center()
                            .gap(space::S3)
                            .p(space::S2)
                            .child(
                                div()
                                    .flex_none()
                                    .pl(space::S2)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("Keyboard shortcuts"),
                            )
                            .child(
                                div().flex_1().child(
                                    TextField::new(&self.input)
                                        .icon(IconName::Keyboard)
                                        .borderless(),
                                ),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .pr(space::S2)
                                    .text_size(text::XS)
                                    .text_color(theme.text_faint)
                                    .child(crate::ui::a11y::text(
                                        "help-count",
                                        crate::format::count_noun(
                                            count as u64,
                                            "shortcut",
                                            "shortcuts",
                                        ),
                                    )),
                            ),
                    )
                    .child(if count == 0 {
                        div()
                            .p(space::S5)
                            .text_color(theme.text_faint)
                            .child(crate::ui::a11y::text("help-empty", "No shortcut matches"))
                            .into_any_element()
                    } else {
                        div()
                            .h(px(540.))
                            .max_h_full()
                            .child(
                                ScrollArea::new("help-scroll", &self.scroll).child(
                                    div()
                                        .flex()
                                        .flex_none()
                                        .gap(space::S6)
                                        .px(space::S4)
                                        .pt(space::S4)
                                        .child(column(left))
                                        .child(column(right)),
                                ),
                            )
                            .into_any_element()
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn row<'a>(sections: &'a [HelpSection], title: &str) -> &'a HelpRow {
        sections
            .iter()
            .flat_map(|section| &section.rows)
            .find(|row| row.title == title)
            .unwrap_or_else(|| panic!("no row titled {title}"))
    }

    /// The reference cannot drift from the keymap: every shortcut that is
    /// bound shows up with its keys, under its section.
    #[test]
    fn every_default_shortcut_is_listed_with_its_keys() {
        let sections = build_sections();
        for shortcut in keymap::default_shortcuts().iter().filter(|s| !s.alias) {
            let section = sections
                .iter()
                .find(|section| section.title == shortcut.section.title())
                .unwrap_or_else(|| panic!("no section for {}", shortcut.title));
            let keys = shortcut.display_keys();
            let listed = section.rows.iter().any(|row| {
                row.title == shortcut.title
                    && row
                        .keys
                        .iter()
                        .any(|k| *k == keys || k.starts_with(&format!("{keys}–")))
            });
            assert!(listed, "{} ({}) is missing", shortcut.title, shortcut.keys);
        }
    }

    #[test]
    fn aliases_are_folded_into_the_shortcut_they_duplicate() {
        let sections = build_sections();
        assert_eq!(row(&sections, "Next").keys, vec!["j", "↓"]);
        assert_eq!(row(&sections, "Open").keys, vec!["↵", "o"]);
        // `cmd-3`…`cmd-9` do not get rows of their own: the row reads
        // `⌘2–⌘9`.
        assert_eq!(
            row(&sections, "Switch to account 1–8").keys,
            vec![if cfg!(windows) {
                "Ctrl+2–Ctrl+9"
            } else {
                "⌘2–⌘9"
            }]
        );
        // `cmd-1` is "All accounts", first in the sidebar; `cmd-0` too.
        assert_eq!(
            row(&sections, "All accounts").keys,
            if cfg!(windows) {
                vec!["Ctrl+1", "Ctrl+0"]
            } else {
                vec!["⌘1", "⌘0"]
            }
        );
        let titles: Vec<&str> = sections
            .iter()
            .flat_map(|section| &section.rows)
            .map(|row| row.title.as_str())
            .collect();
        assert!(!titles.contains(&"Switch to account 2"));
        assert!(!titles.contains(&"Confirm"), "pure aliases stay hidden");
    }

    #[test]
    fn palette_only_commands_local_keys_and_editing_keys_are_included() {
        let sections = build_sections();
        let titles: HashSet<&str> = sections.iter().map(|s| s.title.as_str()).collect();
        for expected in [
            "Navigation",
            "AI",
            "Command palette only",
            local::GROUP_SEARCH,
            local::GROUP_AI_PANEL,
            local::GROUP_AI_COMPOSER,
            local::GROUP_QUICK_PROMPT,
            "Text editing",
        ] {
            assert!(titles.contains(expected), "missing section {expected}");
        }
        for command in keymap::palette_commands() {
            assert_eq!(
                row(&sections, command.title).keys[0],
                format!("{} …", display_keys("cmd-k"))
            );
        }
        for shortcut in local::local_shortcuts() {
            assert!(
                sections.iter().any(|s| s.title == shortcut.group
                    && s.rows.iter().any(|r| r.title == shortcut.title)),
                "{} is missing",
                shortcut.title
            );
        }
        // Text-editing rows are named after their actions, keys merged.
        let word_left = row(&sections, "Select word left");
        assert_eq!(word_left.keys, vec![display_keys("alt-shift-left")]);
        assert!(row(&sections, "Backspace").keys.contains(&"⌫".to_owned()));
        // Every editing binding is represented.
        let editing = sections.iter().find(|s| s.title == "Text editing").unwrap();
        let actions: HashSet<&str> = text_input::key_bindings()
            .iter()
            .map(|binding| binding.action().name())
            .collect();
        assert_eq!(editing.rows.len(), actions.len());
    }

    #[test]
    fn filtering_matches_titles_sections_and_keys() {
        let sections = build_sections();
        let titles = |query: &str| -> Vec<String> {
            filter_sections(&sections, query)
                .into_iter()
                .flat_map(|section| section.rows)
                .map(|row| row.title)
                .collect()
        };
        assert_eq!(titles("").len(), titles("   ").len());
        assert!(titles("archive").contains(&"Archive".to_owned()));
        assert!(titles("ARCHIVE").contains(&"Archive".to_owned()));
        // By section name.
        assert!(titles("compose send").contains(&"Send".to_owned()));
        // By key.
        assert!(titles(&display_keys("cmd-k")).contains(&"Command palette".to_owned()));
        assert!(titles("zzzz-nothing").is_empty());
        // Sections without matches disappear.
        let filtered = filter_sections(&sections, "summarize");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].title, "AI");
    }

    #[test]
    fn action_names_read_as_words() {
        assert_eq!(
            humanize_action("text_input::SelectWordLeft"),
            "Select word left"
        );
        assert_eq!(humanize_action("text_input::Backspace"), "Backspace");
        assert_eq!(humanize_action("Paste"), "Paste");
    }

    #[test]
    fn columns_keep_order_and_balance() {
        let sections = build_sections();
        let total: usize = sections.iter().map(|s| s.rows.len()).sum();
        let (left, right) = split_columns(sections.clone());
        assert!(!left.is_empty() && !right.is_empty());
        let rejoined: Vec<HelpSection> = left.iter().chain(&right).cloned().collect();
        assert_eq!(rejoined, sections);
        let left_rows: usize = left.iter().map(|s| s.rows.len()).sum();
        assert!(
            left_rows * 3 >= total && left_rows * 3 <= total * 2,
            "left column has {left_rows} of {total} rows"
        );
        // One section alone goes left.
        let (left, right) = split_columns(sections[..1].to_vec());
        assert_eq!((left.len(), right.len()), (1, 0));
    }
}
