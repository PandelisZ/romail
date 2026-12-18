//! Command palette (`cmd-k`). Owner: palette agent.
//!
//! **Baseline (shell):** lists every non-alias entry of
//! [`keymap::default_shortcuts`], filters as you type (all words must match
//! the title or section, case-insensitive), `up`/`down` move, `enter` runs
//! the command through the normal action dispatch, `escape` closes.
//!
//! Left for the owner: fuzzy ranking and match highlighting, recently used
//! commands, dynamic entries (go to label…, switch to account…, apply label
//! to selection), hiding commands that do not apply to the current focus.
//!
//! Entry points: [`CommandPalette::new`], [`filter_commands`].

use crate::keymap::{self, Confirm, SelectNext, SelectPrev, Shortcut};
use crate::theme::{Theme, space, text};
use crate::ui::components::{IconName, KeyHint, ListRow, ModalFrame, ScrollArea};
use crate::ui::text_input::{TextField, TextInput, TextInputEvent};
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, ScrollHandle,
    Subscription, Window, div, prelude::*, px,
};

/// Indices of the commands matching `query`, in keymap order.
pub fn filter_commands(commands: &[Shortcut], query: &str) -> Vec<usize> {
    let words: Vec<String> = query
        .split_whitespace()
        .map(|word| word.to_lowercase())
        .collect();
    commands
        .iter()
        .enumerate()
        .filter(|(_, command)| {
            let haystack = format!("{} {}", command.title, command.section.title()).to_lowercase();
            words.iter().all(|word| haystack.contains(word))
        })
        .map(|(ix, _)| ix)
        .collect()
}

const ROW_HEIGHT: f32 = 32.;

pub struct CommandPalette {
    input: Entity<TextInput>,
    commands: Vec<Shortcut>,
    matches: Vec<usize>,
    selected: usize,
    scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DismissEvent> for CommandPalette {}

impl Focusable for CommandPalette {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl CommandPalette {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| TextInput::single_line(window, cx).placeholder("Type a command…"));
        let subscription = cx.subscribe_in(&input, window, Self::on_input_event);
        let commands: Vec<Shortcut> = keymap::all_commands();
        let matches = (0..commands.len()).collect();
        Self {
            input,
            commands,
            matches,
            selected: 0,
            scroll: ScrollHandle::new(),
            _subscriptions: vec![subscription],
        }
    }

    /// Titles of the commands currently listed.
    pub fn visible_titles(&self) -> Vec<&'static str> {
        self.matches
            .iter()
            .map(|ix| self.commands[*ix].title)
            .collect()
    }

    pub fn selected_title(&self) -> Option<&'static str> {
        self.matches
            .get(self.selected)
            .map(|ix| self.commands[*ix].title)
    }

    fn on_input_event(
        &mut self,
        input: &Entity<TextInput>,
        event: &TextInputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TextInputEvent::Changed => {
                self.matches = filter_commands(&self.commands, input.read(cx).text());
                self.selected = 0;
                self.reveal_selected();
                cx.notify();
            }
            TextInputEvent::Submitted => self.run_selected(window, cx),
            _ => {}
        }
    }

    /// Scroll just enough to show the selected row.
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
        cx.notify();
    }

    fn select_next(&mut self, _: &SelectNext, _: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(1, cx);
    }
    fn select_prev(&mut self, _: &SelectPrev, _: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(-1, cx);
    }
    fn confirm(&mut self, _: &Confirm, window: &mut Window, cx: &mut Context<Self>) {
        self.run_selected(window, cx);
    }

    /// Close, then dispatch the command from wherever focus returns to (so
    /// "Archive" acts on the list that was focused before the palette).
    fn run_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(command) = self
            .matches
            .get(self.selected)
            .map(|ix| &self.commands[*ix])
        else {
            return;
        };
        let action = command.action();
        cx.emit(DismissEvent);
        window.defer(cx, move |window, cx| window.dispatch_action(action, cx));
    }
}

impl Render for CommandPalette {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let rows: Vec<_> = self
            .matches
            .iter()
            .enumerate()
            .map(|(row, command_ix)| {
                let command = &self.commands[*command_ix];
                ListRow::new(("command", row))
                    .selected(row == self.selected)
                    .height(px(ROW_HEIGHT))
                    .child(div().truncate().child(command.title))
                    .child(
                        div()
                            .flex_none()
                            .text_size(text::XS)
                            .text_color(theme.text_faint)
                            .child(command.section.title()),
                    )
                    .when(!command.keys.is_empty(), |row| {
                        row.trailing(KeyHint::new(command.display_keys()).subtle())
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.selected = row;
                        this.run_selected(window, cx);
                    }))
            })
            .collect();
        let empty = rows.is_empty();
        div()
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_prev))
            .on_action(cx.listener(Self::confirm))
            .child(
                ModalFrame::new()
                    .width(px(580.))
                    .max_height(px(440.))
                    .flush()
                    .header(
                        div().p(space::S2).child(
                            TextField::new(&self.input)
                                .icon(IconName::Command)
                                .borderless(),
                        ),
                    )
                    .child(if empty {
                        div()
                            .p(space::S5)
                            .text_color(theme.text_faint)
                            .child("No matching commands")
                            .into_any_element()
                    } else {
                        div()
                            .h(px(360.))
                            .max_h_full()
                            .py(space::S1)
                            .child(
                                ScrollArea::new("palette-rows", &self.scroll).child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .flex_none()
                                        .pl(space::S1)
                                        .pr(space::S3)
                                        .children(rows),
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

    #[test]
    fn filtering_matches_all_words_in_title_or_section() {
        let commands: Vec<Shortcut> = keymap::default_shortcuts()
            .into_iter()
            .filter(|s| !s.alias)
            .collect();
        let titles = |query: &str| -> Vec<&str> {
            filter_commands(&commands, query)
                .into_iter()
                .map(|ix| commands[ix].title)
                .collect()
        };
        assert_eq!(titles("").len(), commands.len());
        assert_eq!(titles("go inbox"), vec!["Go to Inbox"]);
        assert!(titles("ARCHIVE").contains(&"Archive"));
        // The section name is searchable too.
        assert!(titles("ai").contains(&"Summarize thread"));
        assert!(titles("zzzz").is_empty());
    }
}
