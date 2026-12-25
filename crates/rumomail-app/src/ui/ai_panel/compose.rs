//! AI assistance around the composer.
//!
//! [`AiComposer`] wraps a [`Composer`] and adds a strip above it:
//!
//! * **Draft reply** (`cmd-shift-r`, or opened by [`open_reply`]): the reply
//!   streams straight into the body, above the quoted text. When it has
//!   finished the strip offers *Keep* (`alt-enter`), *Again* (`cmd-shift-r`)
//!   and *Discard* (`escape`). Typing in the body keeps the text as well.
//! * **Rewrite** (`cmd-alt-r`): pick a style with `1`–`6`; the selection
//!   (or the whole body) is replaced as the rewrite streams in, then the
//!   same keep / again / discard choice applies. Discard puts the original
//!   text back exactly.
//!
//! Nothing here sends mail: the suggestion is text in an editable draft and
//! the user still has to press send. The model's output is inserted as
//! plain text only.
//!
//! The wrapper owns no draft logic. It talks to the composer through
//! `Composer::body()` and re-emits its `DismissEvent`, so it can stand in
//! for the composer wherever the shell shows one.

use super::ai_status;
use super::context::{self, ai_thread};
use super::run::{self, AiRunState, RunHandle};
use crate::keymap::{AiDraftReply, Cancel, display_keys};
use crate::state::{AppState, Mailbox};
use crate::theme::{Theme, radius, space, text};
use crate::ui::components::{Button, Icon, IconName, KeyHint, ModalPlacement};
use crate::ui::composer::{ComposeIntent, Composer};
use crate::ui::help::local::{self, AcceptSuggestion, RewriteSelection};
use crate::ui::shell::{OverlayKind, Shell};
use crate::ui::text_input::{TextInput, TextInputEvent};
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent,
    Subscription, Window, div, prelude::*, px,
};
use rumomail_core::ai::{AiEvent, AiOutput, AiRequest, AiStatus, AiTask, RewriteStyle};
use rumomail_core::{ComposeMode, ThreadKey};
use std::ops::Range;

/// The rewrite styles on keys `1`–`6`.
pub const REWRITE_STYLES: [(&str, RewriteStyle); 6] = [
    ("Proofread", RewriteStyle::Proofread),
    ("Shorter", RewriteStyle::Shorter),
    ("Longer", RewriteStyle::Longer),
    ("Friendlier", RewriteStyle::Friendlier),
    ("More formal", RewriteStyle::MoreFormal),
    ("More direct", RewriteStyle::MoreDirect),
];

/// What the strip is doing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AssistPhase {
    Idle,
    /// A reply was asked for before the composer had its draft.
    WaitingForDraft,
    /// Choosing a rewrite style.
    StyleMenu,
    Streaming,
    /// The suggestion is in the body; keep, redo or discard.
    Review,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SuggestionKind {
    Reply { instructions: Option<String> },
    Rewrite { style: RewriteStyle },
}

/// AI text currently in the body.
#[derive(Clone, Debug)]
struct Suggestion {
    kind: SuggestionKind,
    /// Where the AI text is in the body right now.
    range: Range<usize>,
    /// What was there before (empty for a reply).
    original: String,
    /// Whether `range` already holds AI text instead of `original`.
    replaced: bool,
}

/// Emitted when the strip's phase changes, so the AI panel can mirror it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssistChanged;

pub struct AiComposer {
    composer: Entity<Composer>,
    body: Entity<TextInput>,
    mailbox: Entity<Mailbox>,
    /// The thread being replied to, when the composer is a reply.
    thread: Option<ThreadKey>,
    phase: AssistPhase,
    state: AiRunState,
    suggestion: Option<Suggestion>,
    /// Instructions for a reply that is waiting for the draft.
    pending_instructions: Option<String>,
    /// Body text after our last edit; anything else is the user typing.
    expected: Option<String>,
    run: Option<RunHandle>,
    menu_focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DismissEvent> for AiComposer {}
impl EventEmitter<AssistChanged> for AiComposer {}

impl Focusable for AiComposer {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.composer.focus_handle(cx)
    }
}

/// Open a reply to `thread` in the shell's composer overlay and have the
/// assistant draft it. Returns the view so the caller can follow its state.
pub fn open_reply(
    shell: &mut Shell,
    thread: ThreadKey,
    instructions: Option<String>,
    window: &mut Window,
    cx: &mut Context<Shell>,
) -> Entity<AiComposer> {
    let view = cx.new(|cx| AiComposer::reply(thread, instructions, window, cx));
    shell.open_overlay(
        OverlayKind::Composer,
        ModalPlacement::Center,
        view.clone(),
        window,
        cx,
    );
    view
}

/// What an AI draft leaves for the user to fill in: "[by when]".
fn blanks(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find('[') {
        rest = &rest[start..];
        let Some(end) = rest.find(']') else { break };
        let blank = &rest[..=end];
        // Not a link, a footnote or an empty tick box.
        let words = blank.chars().any(char::is_alphabetic) && !blank.contains('\n');
        if words && !rest[end + 1..].starts_with('(') {
            found.push(blank.to_owned());
        }
        rest = &rest[end + 1..];
    }
    found
}

impl AiComposer {
    /// Add the AI strip to an existing composer. `thread` is the thread it
    /// replies to, if any (needed for "draft reply").
    pub fn wrap(
        composer: Entity<Composer>,
        thread: Option<ThreadKey>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        local::ensure_bound(cx);
        let body = composer.read(cx).body().clone();
        let subscriptions = vec![
            cx.subscribe(&composer, |_, _, _: &DismissEvent, cx| {
                cx.emit(DismissEvent)
            }),
            cx.observe(&composer, |this, _, cx| this.composer_changed(cx)),
            cx.subscribe_in(&body, window, Self::on_body_event),
        ];
        Self {
            composer,
            body,
            mailbox: AppState::mailbox(cx),
            thread,
            phase: AssistPhase::Idle,
            state: AiRunState::Idle,
            suggestion: None,
            pending_instructions: None,
            expected: None,
            run: None,
            menu_focus: cx.focus_handle(),
            _subscriptions: subscriptions,
        }
    }

    /// A reply composer whose body the assistant starts writing as soon as
    /// the draft exists.
    pub fn reply(
        thread: ThreadKey,
        instructions: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let intent = ComposeIntent::Respond {
            thread: thread.clone(),
            mode: ComposeMode::Reply,
        };
        let composer = cx.new(|cx| Composer::new(intent, window, cx));
        let mut this = Self::wrap(composer, Some(thread), window, cx);
        this.pending_instructions = instructions;
        this.phase = AssistPhase::WaitingForDraft;
        this.state = AiRunState::Running;
        this.composer_changed(cx);
        this
    }

    // ---- reading ----

    pub fn composer(&self) -> &Entity<Composer> {
        &self.composer
    }
    pub fn phase(&self) -> &AssistPhase {
        &self.phase
    }
    pub fn state(&self) -> &AiRunState {
        &self.state
    }
    /// The AI text currently in the body, while it is still a suggestion.
    pub fn suggestion_text(&self, cx: &App) -> Option<String> {
        let suggestion = self.suggestion.as_ref()?;
        self.body
            .read(cx)
            .text()
            .get(suggestion.range.clone())
            .map(str::to_owned)
    }

    fn set_phase(&mut self, phase: AssistPhase, cx: &mut Context<Self>) {
        self.phase = phase;
        cx.emit(AssistChanged);
        cx.notify();
    }

    fn fail(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.state = AiRunState::Failed(message.into());
        self.set_phase(AssistPhase::Idle, cx);
    }

    fn unavailable(cx: &App) -> Option<String> {
        match ai_status(cx) {
            Some(AiStatus::Disabled) => Some("The assistant is turned off in Settings.".to_owned()),
            Some(AiStatus::Unavailable { message }) => Some(message),
            _ => None,
        }
    }

    // ---- body edits ----

    /// Replace `range` of the body and remember the result as ours.
    fn edit_body(&mut self, range: Range<usize>, replacement: &str, cx: &mut Context<Self>) {
        self.body.update(cx, |input, cx| {
            input.replace_range(range, replacement, cx);
        });
        self.expected = Some(self.body.read(cx).text().to_owned());
    }

    fn on_body_event(
        &mut self,
        body: &Entity<TextInput>,
        event: &TextInputEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(event, TextInputEvent::Changed) || self.suggestion.is_none() {
            return;
        }
        if self.expected.as_deref() == Some(body.read(cx).text()) {
            return;
        }
        // The user typed: the text is theirs now. A stream still running is
        // stopped, because its insertion point is no longer known.
        if let Some(run) = self.run.take() {
            run.cancel();
        }
        self.suggestion = None;
        self.expected = None;
        self.state = AiRunState::Idle;
        self.set_phase(AssistPhase::Idle, cx);
    }

    fn composer_changed(&mut self, cx: &mut Context<Self>) {
        if self.phase == AssistPhase::WaitingForDraft && self.composer.read(cx).is_ready() {
            let instructions = self.pending_instructions.take();
            self.start_reply(instructions, cx);
        }
        cx.notify();
    }

    // ---- reply ----

    /// Write a reply at the top of the body.
    pub fn start_reply(&mut self, instructions: Option<String>, cx: &mut Context<Self>) {
        let Some(key) = self.thread.clone() else {
            self.fail(
                "This message is not a reply, so there is nothing to answer.",
                cx,
            );
            return;
        };
        if let Some(message) = Self::unavailable(cx) {
            self.fail(message, cx);
            return;
        }
        if !self.composer.read(cx).is_ready() {
            self.pending_instructions = instructions;
            self.state = AiRunState::Running;
            self.set_phase(AssistPhase::WaitingForDraft, cx);
            return;
        }
        self.discard_suggestion(cx);
        self.suggestion = Some(Suggestion {
            kind: SuggestionKind::Reply {
                instructions: instructions.clone(),
            },
            range: 0..0,
            original: String::new(),
            replaced: true,
        });
        self.expected = Some(self.body.read(cx).text().to_owned());
        let (service, ai, me) = {
            let mailbox = self.mailbox.read(cx);
            (
                mailbox.service(),
                mailbox.ai(),
                context::me(mailbox.account(key.account_id)),
            )
        };
        let guard = context::code_guard(cx);
        let profile = crate::ui::learn::profile(cx);
        self.state = AiRunState::Running;
        self.run = Some(run::start(
            cx,
            ai,
            move || {
                let detail = service.load_thread(&key)?;
                let thread = ai_thread(service.as_ref(), &detail, guard.as_ref());
                Ok(AiRequest::new(AiTask::DraftReply {
                    thread,
                    me,
                    instructions,
                })
                .with_profile(profile))
            },
            Self::on_event,
        ));
        self.set_phase(AssistPhase::Streaming, cx);
    }

    // ---- rewrite ----

    fn open_style_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.phase == AssistPhase::Streaming || self.phase == AssistPhase::WaitingForDraft {
            return;
        }
        if self.body.read(cx).text().trim().is_empty() {
            self.fail("Write something to rewrite first.", cx);
            return;
        }
        if let Some(message) = Self::unavailable(cx) {
            self.fail(message, cx);
            return;
        }
        // A suggestion under review is kept; the rewrite then works on it.
        self.accept(cx);
        self.state = AiRunState::Idle;
        window.focus(&self.menu_focus, cx);
        self.set_phase(AssistPhase::StyleMenu, cx);
    }

    fn focus_body(&self, window: &mut Window, cx: &mut App) {
        let handle = self.body.focus_handle(cx);
        window.focus(&handle, cx);
    }

    fn close_style_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_body(window, cx);
        self.set_phase(AssistPhase::Idle, cx);
    }

    /// Rewrite the selection, or the whole body when nothing is selected.
    pub fn start_rewrite(&mut self, style: RewriteStyle, cx: &mut Context<Self>) {
        let (range, original) = {
            let input = self.body.read(cx);
            let selection = input.selection();
            if selection.is_empty() {
                (0..input.text().len(), input.text().to_owned())
            } else {
                (selection, input.selected_text().to_owned())
            }
        };
        if original.trim().is_empty() {
            self.fail("Write something to rewrite first.", cx);
            return;
        }
        // The original stays in place until the first words arrive.
        self.suggestion = Some(Suggestion {
            kind: SuggestionKind::Rewrite {
                style: style.clone(),
            },
            range,
            original: original.clone(),
            replaced: false,
        });
        self.expected = Some(self.body.read(cx).text().to_owned());
        self.state = AiRunState::Running;
        let task = AiTask::Rewrite {
            text: original,
            style,
        };
        self.run = Some(run::start(
            cx,
            AppState::ai(cx),
            move || Ok(AiRequest::new(task)),
            Self::on_event,
        ));
        self.set_phase(AssistPhase::Streaming, cx);
    }

    // ---- stream ----

    fn on_event(&mut self, event: AiEvent, cx: &mut Context<Self>) {
        let Some(mut suggestion) = self.suggestion.take() else {
            return;
        };
        match &event {
            AiEvent::Started => {}
            AiEvent::Delta { text } => {
                if suggestion.replaced {
                    let at = suggestion.range.end;
                    self.edit_body(at..at, text, cx);
                    suggestion.range.end += text.len();
                } else {
                    // The first words of a rewrite replace the original.
                    self.edit_body(suggestion.range.clone(), text, cx);
                    suggestion.range.end = suggestion.range.start + text.len();
                    suggestion.replaced = true;
                }
            }
            AiEvent::Done { output } => {
                let mut final_text = match output {
                    AiOutput::Draft { body, .. } => body.trim_end().to_owned(),
                    AiOutput::Text { text } => text.trim_end().to_owned(),
                    _ => String::new(),
                };
                if final_text.is_empty() {
                    self.suggestion = Some(suggestion);
                    self.discard_suggestion(cx);
                    self.run = None;
                    self.fail("The assistant returned nothing to use.", cx);
                    return;
                }
                if matches!(suggestion.kind, SuggestionKind::Reply { .. }) {
                    // Keep the reply apart from whatever follows it.
                    let rest_is_empty = self.body.read(cx).text()[suggestion.range.end..]
                        .trim()
                        .is_empty();
                    if !rest_is_empty {
                        final_text.push_str("\n\n");
                    }
                }
                self.edit_body(suggestion.range.clone(), &final_text, cx);
                suggestion.range.end = suggestion.range.start + final_text.len();
                suggestion.replaced = true;
                let caret = suggestion.range.start + final_text.trim_end().len();
                self.body
                    .update(cx, |input, cx| input.set_selection(caret..caret, cx));
                let blanks = blanks(&final_text);
                self.composer
                    .update(cx, |composer, _| composer.expect_filled(blanks));
            }
            AiEvent::Failed { .. } | AiEvent::Cancelled => {}
        }
        self.suggestion = Some(suggestion);
        match AiRunState::after(&event) {
            None => cx.notify(),
            Some(AiRunState::Done) => {
                self.run = None;
                self.state = AiRunState::Done;
                self.set_phase(AssistPhase::Review, cx);
            }
            Some(state) => {
                // Stopped or failed half-way: put things back.
                self.run = None;
                self.discard_suggestion(cx);
                self.state = state;
                self.set_phase(AssistPhase::Idle, cx);
            }
        }
    }

    // ---- keep / again / discard ----

    /// Keep the suggestion: it becomes ordinary body text.
    pub fn accept(&mut self, cx: &mut Context<Self>) {
        if self.phase != AssistPhase::Review {
            return;
        }
        self.suggestion = None;
        self.expected = None;
        self.state = AiRunState::Idle;
        self.set_phase(AssistPhase::Idle, cx);
    }

    /// Remove the AI text and restore what it replaced.
    fn discard_suggestion(&mut self, cx: &mut Context<Self>) {
        let Some(suggestion) = self.suggestion.take() else {
            return;
        };
        let in_range = self
            .body
            .read(cx)
            .text()
            .get(suggestion.range.clone())
            .is_some();
        if suggestion.replaced
            && in_range
            && !(suggestion.range.is_empty() && suggestion.original.is_empty())
        {
            let start = suggestion.range.start;
            self.edit_body(suggestion.range, &suggestion.original, cx);
            let end = start + suggestion.original.len();
            self.body.update(cx, |input, cx| {
                input.set_selection(start..end, cx);
            });
        }
        self.expected = None;
    }

    /// Stop a running request or throw away the suggestion under review.
    /// Returns whether there was anything to do.
    pub fn discard(&mut self, cx: &mut Context<Self>) -> bool {
        match self.phase {
            AssistPhase::Idle | AssistPhase::StyleMenu => false,
            AssistPhase::WaitingForDraft | AssistPhase::Streaming | AssistPhase::Review => {
                if let Some(run) = self.run.take() {
                    run.cancel();
                }
                self.pending_instructions = None;
                self.discard_suggestion(cx);
                self.state = AiRunState::Cancelled;
                self.set_phase(AssistPhase::Idle, cx);
                true
            }
        }
    }

    /// Do the last request again (or draft a reply when there was none).
    pub fn regenerate(&mut self, cx: &mut Context<Self>) {
        if matches!(
            self.phase,
            AssistPhase::Streaming | AssistPhase::WaitingForDraft | AssistPhase::StyleMenu
        ) {
            return;
        }
        match self.suggestion.as_ref().map(|s| s.kind.clone()) {
            Some(SuggestionKind::Rewrite { style }) => {
                // Back to the original, select it again, rewrite it again.
                self.discard_suggestion(cx);
                self.start_rewrite(style, cx);
            }
            Some(SuggestionKind::Reply { instructions }) => self.start_reply(instructions, cx),
            None => self.start_reply(None, cx),
        }
    }

    fn on_menu_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.phase != AssistPhase::StyleMenu {
            return;
        }
        let key = event.keystroke.key.as_str();
        if let Some(index) = key.parse::<usize>().ok().filter(|n| (1..=6).contains(n)) {
            cx.stop_propagation();
            self.focus_body(window, cx);
            self.start_rewrite(REWRITE_STYLES[index - 1].1.clone(), cx);
        }
    }

    fn render_strip(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = Theme::get(cx).clone();
        let label = |message: String, color: gpui::Hsla| {
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(text::SM)
                .text_color(color)
                .child(message)
        };
        let hint = |keys: &str, what: &'static str| {
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(space::S1)
                .text_size(text::XS)
                .text_color(theme.text_faint)
                .child(KeyHint::keys(keys).subtle())
                .child(what)
        };
        let strip = div()
            .id("ai-assist-strip")
            .debug_selector(|| "ai-assist-strip".into())
            // Never squeezed: the composer below gives up height instead.
            .flex_none()
            // Only the style menu takes keys. Otherwise a click here would
            // leave the composer's own keys and buttons with nobody.
            .when(self.phase == AssistPhase::StyleMenu, |el| {
                el.track_focus(&self.menu_focus)
                    .on_key_down(cx.listener(Self::on_menu_key))
            })
            .flex()
            .items_center()
            .gap(space::S2)
            .min_h(px(36.))
            .px(space::S3)
            .py(space::S1_5)
            .rounded(radius::LG)
            .border_1()
            .border_color(if self.phase == AssistPhase::StyleMenu {
                theme.border_focused
            } else {
                theme.border_strong
            })
            .bg(theme.elevated)
            .shadow(theme.shadow_popover())
            .font_family(theme.font_ui.clone())
            .child(
                Icon::new(IconName::Sparkles)
                    .size(px(14.))
                    .color(theme.accent),
            );
        match &self.phase {
            AssistPhase::WaitingForDraft | AssistPhase::Streaming => {
                let what = match self.suggestion.as_ref().map(|s| &s.kind) {
                    Some(SuggestionKind::Rewrite { .. }) => "Rewriting…",
                    _ => "Writing a reply…",
                };
                strip
                    .child(label(what.to_owned(), theme.text))
                    .child(hint("escape", "stop"))
            }
            AssistPhase::Review => {
                let what = match self.suggestion.as_ref().map(|s| &s.kind) {
                    Some(SuggestionKind::Rewrite { .. }) => "Rewritten. Keep it?",
                    _ => "Suggested reply. Edit it freely, nothing is sent until you send.",
                };
                strip
                    .child(label(what.to_owned(), theme.text))
                    .child(
                        Button::new("ai-keep", "Keep")
                            .small()
                            .primary()
                            .key(display_keys("alt-enter"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.accept(cx);
                                this.focus_body(window, cx);
                            })),
                    )
                    .child(
                        Button::new("ai-again", "Again")
                            .small()
                            .key(display_keys("cmd-shift-r"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.regenerate(cx);
                                this.focus_body(window, cx);
                            })),
                    )
                    .child(
                        Button::new("ai-discard", "Discard")
                            .small()
                            .ghost()
                            .key(display_keys("escape"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.discard(cx);
                                this.focus_body(window, cx);
                            })),
                    )
            }
            AssistPhase::StyleMenu => strip
                .child(
                    div()
                        .flex_none()
                        .text_size(text::SM)
                        .text_color(theme.text)
                        .child("Rewrite:"),
                )
                .children(
                    REWRITE_STYLES
                        .iter()
                        .enumerate()
                        .map(|(index, (name, style))| {
                            let style = style.clone();
                            Button::new(("ai-style", index), *name)
                                .small()
                                .key((index + 1).to_string())
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.focus_body(window, cx);
                                    this.start_rewrite(style.clone(), cx);
                                }))
                        }),
                )
                .child(div().flex_1())
                .child(hint("escape", "cancel")),
            AssistPhase::Idle => {
                let (message, color) = match &self.state {
                    AiRunState::Failed(message) => (message.clone(), theme.danger),
                    AiRunState::Cancelled => (
                        "Stopped. Your text is unchanged.".to_owned(),
                        theme.text_muted,
                    ),
                    _ => ("Assistant".to_owned(), theme.text_muted),
                };
                strip
                    .child(label(message, color))
                    .when(self.thread.is_some(), |el| {
                        el.child(hint("cmd-shift-r", "draft reply"))
                    })
                    .child(hint("cmd-alt-r", "rewrite"))
            }
        }
    }
}

impl Render for AiComposer {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .key_context(local::context::AI_ASSIST)
            // The composer closes on `escape`; while a suggestion is in
            // flight or under review, escape belongs to the suggestion.
            .capture_action(cx.listener(|this, _: &Cancel, window, cx| {
                if this.phase == AssistPhase::StyleMenu {
                    this.close_style_menu(window, cx);
                    cx.stop_propagation();
                } else if this.discard(cx) {
                    cx.stop_propagation();
                }
            }))
            .on_action(cx.listener(|this, _: &AcceptSuggestion, _, cx| this.accept(cx)))
            .on_action(cx.listener(|this, _: &AiDraftReply, _, cx| this.regenerate(cx)))
            .on_action(cx.listener(|this, _: &RewriteSelection, window, cx| {
                this.open_style_menu(window, cx);
            }))
            .flex()
            .flex_col()
            .gap(space::S2)
            .min_h_0()
            .max_h_full()
            .child(self.render_strip(cx))
            // Leftover (560x420): the strip sits above the composer and the
            // composer shrinks under it; they never overlap.
            .child(
                div()
                    .debug_selector(|| "ai-assist-composer".into())
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .child(self.composer.clone()),
            )
    }
}
