//! Choosing the AI behind RumoMail: the accounts found on this computer, the
//! browser sign-ins, or an API key. A step of the first run
//! ([`crate::ui::onboarding`]) and a dialog of its own (`ConnectAssistant`,
//! Settings > Assistant).
//!
//! A choice counts once the AI has answered: its first sentence is shown, and
//! only then is it saved. That request has no mail in it.
//!
//! Keyboard: `up` / `down` (`k` / `j`) and `enter`; `escape` leaves the key
//! form, or stops what is running.

use crate::brand::Provider;
use crate::integration::connect;
use crate::keymap::{Cancel, Confirm, context, display_keys};
use crate::state::AppState;
use crate::theme::{Theme, radius, space, text};
use crate::ui::a11y::{self, Accessible as _};
use crate::ui::components::motion::flourish::{Flourish, FlourishIcon};
use crate::ui::components::motion::{self, Easing, Pulse, lerp};
use crate::ui::components::{Button, Icon, IconName, KeyHint, ModalFrame};
use crate::ui::settings::prefs;
use crate::ui::text_input::{TextField, TextInput, TextInputEvent};
use gpui::{
    AnyElement, App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    FontWeight, KeyDownEvent, Role, SharedString, Subscription, Window, div, prelude::*, px,
};
use rumomail_ai::connect::{Assistant, Found, KEY_PROVIDERS, KeyProvider};
use rumomail_core::CancelToken;
use rumomail_core::config::AppConfig;
use std::time::{Duration, Instant};

const THIS: &str = if cfg!(windows) { "this PC" } else { "this Mac" };

/// How fast the first sentence is written out.
const CHARS_PER_SECOND: f32 = 42.;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupEvent {
    /// The AI answered and is saved.
    Connected,
    /// `enter` once it is connected.
    Continue,
}

/// What a card does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    /// Ready to use, or after a sign-in in the browser.
    Account { which: Assistant, ready: bool },
    /// Asks for a key of this provider.
    Key {
        provider: &'static KeyProvider,
        /// The card for every other provider.
        any: bool,
    },
}

/// One card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Card {
    pub choice: Choice,
    pub title: &'static str,
    pub detail: String,
    /// Whose service it is; several for the card that stands for them all.
    marks: &'static [Provider],
}

impl Card {
    fn ready(&self) -> bool {
        matches!(self.choice, Choice::Account { ready: true, .. })
    }
}

fn key_provider(id: &str) -> &'static KeyProvider {
    KeyProvider::get(id).unwrap_or(&KEY_PROVIDERS[0])
}

/// The cards for what was found, those ready to use first.
pub fn cards(found: &Found) -> Vec<Card> {
    let account = |which: Assistant, ready| Choice::Account { which, ready };
    let key = |id| Choice::Key {
        provider: key_provider(id),
        any: false,
    };
    let claude = found.claude.as_ref();
    let mut cards = vec![
        Card {
            choice: account(Assistant::ChatGpt, found.chatgpt || found.codex_signed_in),
            title: "ChatGPT",
            detail: match (found.chatgpt, found.codex) {
                _ if found.codex_signed_in => format!("Codex is signed in on {THIS}"),
                (true, _) => format!("Signed in on {THIS}"),
                (false, true) => "Codex found. Sign in with your browser".into(),
                (false, false) => "Sign in with your ChatGPT plan in your browser".into(),
            },
            marks: &[Provider::OpenAi],
        },
        Card {
            choice: match claude {
                Some(claude) => account(Assistant::Claude, claude.signed_in),
                None => key("anthropic"),
            },
            title: "Claude",
            detail: match claude {
                Some(claude) if claude.signed_in => {
                    format!("Claude Code is signed in on {THIS}")
                }
                Some(_) => "Sign Claude Code in with your browser".into(),
                None => "With an Anthropic API key, or install Claude Code first".into(),
            },
            marks: &[Provider::Claude],
        },
        Card {
            choice: key("gemini"),
            title: "Google Gemini",
            detail: "With an API key from Google AI Studio".into(),
            marks: &[Provider::Gemini],
        },
    ];
    if found.supergrok {
        cards.push(Card {
            choice: account(Assistant::SuperGrok, true),
            title: "SuperGrok",
            detail: format!("Signed in on {THIS}"),
            marks: &[Provider::Grok],
        });
    }
    cards.push(Card {
        choice: Choice::Key {
            provider: key_provider("openai"),
            any: true,
        },
        title: "Another API key",
        detail: "OpenAI, Anthropic, OpenRouter or xAI".into(),
        marks: &[
            Provider::OpenAi,
            Provider::Claude,
            Provider::OpenRouter,
            Provider::Grok,
        ],
    });
    cards.sort_by_key(|card| !card.ready());
    cards
}

/// Use `which` for everything the user asked RumoMail's AI to do.
pub fn choose(config: &mut AppConfig, which: Assistant) {
    let before = config.ai.model.take();
    // Canvas runs an agent with a shell, which is never given an API key.
    let agent = match which {
        Assistant::Key(_) => Assistant::ChatGpt,
        account => account,
    };
    let own = config.canvas.model.is_some()
        && config.canvas.model != before
        && config.canvas.model != Some(Assistant::ChatGpt.model());
    if !own {
        config.canvas.model = Some(agent.model());
    }
    config.ai.enabled = true;
    config.ai.model = Some(which.model());
    // Its quick model sorts: `models::sorter`.
    config.channels.model = None;
}

#[derive(Clone, Debug, PartialEq)]
enum Phase {
    Choosing,
    /// In the browser.
    SigningIn(Assistant),
    /// Waiting for its first words.
    Asking(Assistant),
    Connected {
        which: Assistant,
        hello: SharedString,
    },
    Failed(SharedString),
}

/// Stops the work when the screen goes away.
struct Work(CancelToken);

impl Drop for Work {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

pub struct AssistantSetup {
    focus_handle: FocusHandle,
    /// A dialog of its own rather than a page of the first run.
    dialog: bool,
    found: Option<Found>,
    looking: bool,
    cursor: usize,
    /// The key form is open, for this provider.
    form: Option<&'static KeyProvider>,
    /// The provider follows what is typed until the user picks one.
    picked: bool,
    key: Entity<TextInput>,
    phase: Phase,
    work: Option<Work>,
    /// When the cards came in, and when the AI answered.
    shown_at: Option<Instant>,
    answered_at: Option<Instant>,
    check: Pulse,
    _subscription: Subscription,
}

impl EventEmitter<SetupEvent> for AssistantSetup {}
impl EventEmitter<DismissEvent> for AssistantSetup {}

impl Focusable for AssistantSetup {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self.form {
            Some(_) if !self.busy() => self.key.focus_handle(cx),
            _ => self.focus_handle.clone(),
        }
    }
}

impl AssistantSetup {
    pub fn new(dialog: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let key = cx.new(|cx| {
            TextInput::single_line(window, cx)
                .labelled("API key")
                .masked()
        });
        let subscription = cx.subscribe(&key, |this, _, event: &TextInputEvent, cx| match event {
            TextInputEvent::Submitted => this.submit_key(cx),
            TextInputEvent::Changed => this.key_changed(cx),
            _ => {}
        });
        let mut this = Self {
            focus_handle: cx.focus_handle(),
            dialog,
            found: None,
            looking: false,
            cursor: 0,
            form: None,
            picked: false,
            key,
            phase: Phase::Choosing,
            work: None,
            shown_at: None,
            answered_at: None,
            check: Pulse::new(Flourish::DURATION),
            _subscription: subscription,
        };
        if dialog {
            this.look(cx);
        }
        this
    }

    /// Look at this computer, once.
    pub fn look(&mut self, cx: &mut Context<Self>) {
        if self.looking || self.found.is_some() {
            return;
        }
        self.looking = true;
        let connect = connect::get(cx);
        cx.spawn(async move |this, cx| {
            let found = cx.background_spawn(async move { connect.find() }).await;
            this.update(cx, |this, cx| {
                this.looking = false;
                this.found = Some(found);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub fn cards(&self) -> Vec<Card> {
        self.found.as_ref().map(cards).unwrap_or_default()
    }

    pub fn connected(&self) -> Option<Assistant> {
        match self.phase {
            Phase::Connected { which, .. } => Some(which),
            _ => None,
        }
    }

    pub fn error(&self) -> Option<&str> {
        match &self.phase {
            Phase::Failed(message) => Some(message),
            _ => None,
        }
    }

    /// The provider the key form is for, while it is open.
    pub fn form(&self) -> Option<&'static KeyProvider> {
        self.form
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn busy(&self) -> bool {
        matches!(self.phase, Phase::SigningIn(_) | Phase::Asking(_))
    }

    /// Give the keyboard to whatever takes it now.
    fn refocus(&self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle(cx), cx);
    }

    /// A key while no text field has the keyboard. Whether it was used.
    pub fn press(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        match key {
            "down" | "j" => self.step(1, cx),
            "up" | "k" => self.step(-1, cx),
            "enter" => self.activate(window, cx),
            _ => return false,
        }
        true
    }

    fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = self.cards().len();
        if count == 0 || self.busy() || self.form.is_some() {
            return;
        }
        self.cursor = self.cursor.saturating_add_signed(delta).min(count - 1);
        self.forget(cx);
    }

    /// Back to choosing after an answer or an error.
    fn forget(&mut self, cx: &mut Context<Self>) {
        if !self.busy() {
            self.phase = Phase::Choosing;
        }
        cx.notify();
    }

    fn activate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.connected().is_some() {
            cx.emit(SetupEvent::Continue);
            if self.dialog {
                cx.emit(DismissEvent);
            }
            return;
        }
        if self.busy() {
            return;
        }
        if self.form.is_some() {
            return self.submit_key(cx);
        }
        let Some(card) = self.cards().into_iter().nth(self.cursor) else {
            return;
        };
        match card.choice {
            Choice::Account { which, ready } => self.connect(which, ready, cx),
            Choice::Key { provider, any } => {
                self.picked = !any;
                self.open_form(provider, cx);
                self.refocus(window, cx);
            }
        }
    }

    fn open_form(&mut self, provider: &'static KeyProvider, cx: &mut Context<Self>) {
        self.form = Some(provider);
        self.phase = Phase::Choosing;
        self.key.update(cx, |input, cx| {
            input.set_placeholder(provider.hint, cx);
        });
        cx.notify();
    }

    fn key_changed(&mut self, cx: &mut Context<Self>) {
        // Emptied after it worked, not edited.
        if self.form.is_none() {
            return;
        }
        self.forget(cx);
        if !self.picked
            && let Some(provider) = KeyProvider::of_key(self.key.read(cx).text())
        {
            self.form = Some(provider);
        }
    }

    fn submit_key(&mut self, cx: &mut Context<Self>) {
        let Some(provider) = self.form.filter(|_| !self.busy()) else {
            return;
        };
        let key = self.key.read(cx).text().trim().to_owned();
        if key.is_empty() {
            self.phase = Phase::Failed("Paste your key first.".into());
            cx.notify();
            return;
        }
        self.phase = Phase::Asking(Assistant::Key(provider));
        let config = AppState::get(cx).config.ai.clone();
        self.run(
            Assistant::Key(provider),
            move |connect, cancel| connect.add_key(provider, &key, &config, cancel),
            cx,
        );
    }

    fn connect(&mut self, which: Assistant, ready: bool, cx: &mut Context<Self>) {
        if !ready {
            self.phase = Phase::SigningIn(which);
            let cancel = CancelToken::new();
            self.work = Some(Work(cancel.clone()));
            let connect = connect::get(cx);
            cx.spawn(async move |this, cx| {
                let token = cancel.clone();
                let done = cx
                    .background_spawn(async move { connect.sign_in(which, &token) })
                    .await;
                this.update(cx, |this, cx| {
                    if cancel.is_cancelled() {
                        return;
                    }
                    match done {
                        Ok(()) => {
                            this.found =
                                this.found.take().map(|found| signed_in(found, which, true));
                            this.follow(which);
                            this.connect(which, true, cx);
                        }
                        Err(reason) => {
                            this.phase =
                                Phase::Failed(format!("Could not sign in: {reason}").into());
                        }
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
            cx.notify();
            return;
        }
        self.phase = Phase::Asking(which);
        let config = AppState::get(cx).config.ai.clone();
        self.run(
            which,
            move |connect, cancel| connect.greet(which, &config, cancel),
            cx,
        );
    }

    /// Keep the cursor on `which` when the cards change places.
    fn follow(&mut self, which: Assistant) {
        if let Some(ix) = self.cards().iter().position(
            |card| matches!(card.choice, Choice::Account { which: it, .. } if it == which),
        ) {
            self.cursor = ix;
        }
    }

    fn run(
        &mut self,
        which: Assistant,
        ask: impl FnOnce(&dyn connect::Connect, &CancelToken) -> Result<String, String> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let cancel = CancelToken::new();
        self.work = Some(Work(cancel.clone()));
        let connect = connect::get(cx);
        cx.spawn(async move |this, cx| {
            let token = cancel.clone();
            let answer = cx
                .background_spawn(async move { ask(connect.as_ref(), &token) })
                .await;
            this.update(cx, |this, cx| {
                if !cancel.is_cancelled() {
                    this.answered(which, answer, cx);
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn answered(
        &mut self,
        which: Assistant,
        answer: Result<String, String>,
        cx: &mut Context<Self>,
    ) {
        match answer {
            Ok(hello) => {
                let now = motion::now(cx);
                let reduce = motion::prefs(cx).reduce_motion;
                a11y::announce(format!("{} is connected. {hello}", which.name()), cx);
                self.phase = Phase::Connected {
                    which,
                    hello: hello.into(),
                };
                self.answered_at = Some(now);
                self.check.trigger(now, reduce);
                self.form = None;
                // A key is not kept on screen.
                self.key.update(cx, |input, cx| input.clear(cx));
                prefs::update_config(cx, |config| choose(config, which));
                cx.emit(SetupEvent::Connected);
            }
            Err(message) => {
                // Found signed in, but that has ended: the card now leads
                // to the browser instead of trying the same again.
                let ended = matches!(which, Assistant::ChatGpt | Assistant::Claude)
                    && message.contains("not signed in");
                let message = if ended {
                    self.found = self.found.take().map(|it| signed_in(it, which, false));
                    self.follow(which);
                    format!(
                        "The {} sign-in on {THIS} has ended. Sign in again with your browser.",
                        which.name()
                    )
                } else {
                    message
                };
                a11y::announce(message.clone(), cx);
                self.phase = Phase::Failed(message.into());
            }
        }
        cx.notify();
    }

    /// `escape`: stop, or leave the key form. Whether there was anything to
    /// leave.
    pub fn back(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.busy() {
            self.work = None;
            self.phase = Phase::Choosing;
        } else if self.form.take().is_some() {
            self.phase = Phase::Choosing;
            self.key.update(cx, |input, cx| input.clear(cx));
        } else {
            return false;
        }
        self.refocus(window, cx);
        cx.notify();
        true
    }

    /// Whether a text field has the keyboard.
    pub fn typing(&self, window: &Window, cx: &App) -> bool {
        self.key.focus_handle(cx).is_focused(window)
    }
}

fn signed_in(mut found: Found, which: Assistant, signed_in: bool) -> Found {
    match which {
        Assistant::ChatGpt => {
            found.chatgpt = signed_in;
            found.codex_signed_in &= signed_in;
        }
        Assistant::Claude => {
            if let Some(claude) = found.claude.as_mut() {
                claude.signed_in = signed_in;
            }
        }
        Assistant::SuperGrok => found.supergrok = signed_in,
        Assistant::Key(_) => {}
    }
    found
}

/// How far element `ix` of a group that appeared at `since` has come in:
/// 0..1, eased.
pub(crate) fn arrival(since: Option<Instant>, ix: usize, now: Instant, reduce: bool) -> f32 {
    let Some(since) = since.filter(|_| !reduce) else {
        return 1.;
    };
    let delay = motion::scaled(Duration::from_millis(60 * ix as u64)).as_secs_f32();
    let length = motion::scaled(Duration::from_millis(460)).as_secs_f32();
    let at = now.saturating_duration_since(since).as_secs_f32();
    Easing::EaseOutQuint.apply((at - delay) / length)
}

// ---- drawing ----

impl AssistantSetup {
    fn render_card(
        &self,
        ix: usize,
        card: &Card,
        arrival: f32,
        theme: &Theme,
        now: Instant,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let active = ix == self.cursor;
        let working = match &self.phase {
            Phase::SigningIn(it) => Some((*it, "Waiting for your browser…")),
            Phase::Asking(it) => Some((*it, "Saying hello…")),
            _ => None,
        }
        .filter(|_| active);
        let connected = self.connected().filter(|_| active);
        let detail: SharedString = match (working, connected) {
            (Some((_, what)), _) => what.into(),
            (None, Some(it)) => format!("Connected. Uses your {} account", it.company()).into(),
            _ => card.detail.clone().into(),
        };
        div()
            .a11y(
                ("assistant-card", ix),
                Role::Button,
                format!("{}. {detail}", card.title),
            )
            .debug_selector(move || format!("assistant-card-{ix}"))
            .aria_selected(active)
            .relative()
            .top(px(lerp(14., 0., arrival)))
            .opacity(arrival)
            .flex()
            .items_center()
            .gap(space::S3)
            .h(px(56.))
            .px(space::S3)
            .rounded(radius::LG)
            .border_1()
            .border_color(if active { theme.accent } else { theme.border })
            .bg(if active {
                theme.selection
            } else {
                theme.control_fill
            })
            .cursor_pointer()
            .when(!active, |el| {
                let hover = theme.control_fill_hover;
                el.hover(move |style| style.bg(hover))
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                if this.busy() {
                    return;
                }
                if this.cursor != ix {
                    this.cursor = ix;
                    this.forget(cx);
                }
                if this.connected().is_none() {
                    this.activate(window, cx);
                }
            }))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(px(32.))
                    .flex_wrap()
                    .content_center()
                    .gap(px(3.))
                    .rounded(radius::MD)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.surface)
                    .children(card.marks.iter().map(|mark| {
                        let size = if card.marks.len() > 1 { 11. } else { 20. };
                        mark.mark(px(size), theme)
                    })),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_size(text::BASE)
                            .font_weight(FontWeight::MEDIUM)
                            .child(card.title),
                    )
                    .child(
                        div()
                            .text_size(text::SM)
                            .text_color(theme.text_muted)
                            .truncate()
                            .child(detail),
                    ),
            )
            .child(if connected.is_some() {
                FlourishIcon::new(Flourish::Copied, self.check.progress(now))
                    .size(px(16.))
                    .into_any_element()
            } else if working.is_some() {
                Icon::new(IconName::Hourglass)
                    .size(px(15.))
                    .color(theme.accent)
                    .into_any_element()
            } else if card.ready() {
                div()
                    .flex_none()
                    .px(space::S2)
                    .py(px(2.))
                    .rounded(radius::FULL)
                    .bg(theme.accent_subtle)
                    .text_size(text::XS)
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.accent_text)
                    .child("Ready")
                    .into_any_element()
            } else {
                Icon::new(IconName::ChevronRight)
                    .size(px(14.))
                    .color(theme.text_faint)
                    .into_any_element()
            })
            .into_any_element()
    }

    fn render_form(
        &self,
        provider: &'static KeyProvider,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let busy = self.busy();
        div()
            .flex()
            .flex_col()
            .gap(space::S3)
            .child(div().flex().flex_wrap().gap(space::S1_5).children(
                KEY_PROVIDERS.iter().enumerate().map(|(ix, it)| {
                    Button::new(("assistant-key-provider", ix), it.name)
                        .small()
                        .provider(Provider::of(it.id))
                        .selected(it == provider)
                        .disabled(busy)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.picked = true;
                            this.open_form(&KEY_PROVIDERS[ix], cx);
                            this.refocus(window, cx);
                        }))
                }),
            ))
            .child(
                TextField::new(&self.key)
                    .label("API key")
                    .invalid(self.error().is_some()),
            )
            .child(
                div()
                    .text_size(text::SM)
                    .line_height(px(18.))
                    .text_color(theme.text_muted)
                    .child(a11y::text(
                        "assistant-key-note",
                        format!(
                            "{} bills this key for what you use. It is kept in {} and tried with \
                             one short hello.",
                            provider.name,
                            if cfg!(windows) {
                                "Windows Credential Manager"
                            } else {
                                "your Keychain"
                            },
                        ),
                    )),
            )
            .child(
                div()
                    .flex()
                    .gap(space::S2)
                    .child(
                        Button::new("assistant-key-back", "Back")
                            .ghost()
                            .key(display_keys("escape"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.back(window, cx);
                            })),
                    )
                    .child(
                        Button::new("assistant-key-get", "Get a key")
                            .icon(IconName::PopOut)
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(provider) = this.form {
                                    cx.open_url(provider.url);
                                }
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new(
                            "assistant-key-connect",
                            if busy { "Trying it…" } else { "Connect" },
                        )
                        .primary()
                        .key(display_keys("enter"))
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| this.submit_key(cx))),
                    ),
            )
            .into_any_element()
    }

    /// The first sentence, written out, and what is sent where.
    fn render_hello(
        &self,
        which: Assistant,
        hello: &SharedString,
        theme: &Theme,
        now: Instant,
        reduce: bool,
    ) -> (AnyElement, bool) {
        let elapsed = self
            .answered_at
            .map_or(Duration::ZERO, |at| now.saturating_duration_since(at))
            .as_secs_f32()
            / motion::time_scale().max(0.01);
        let count = hello.chars().count();
        let shown = if reduce {
            count
        } else {
            (elapsed * CHARS_PER_SECOND) as usize
        };
        let written: String = hello.chars().take(shown).collect();
        let rest: String = hello.chars().skip(shown).collect();
        let canvas = matches!(which, Assistant::Key(_));
        let element = div()
            .flex()
            .flex_col()
            .gap(space::S2)
            .child(
                div()
                    .a11y_text("assistant-hello", hello.clone())
                    .p(space::S3)
                    .rounded(radius::LG)
                    .bg(theme.accent_subtle)
                    .text_size(text::BODY)
                    .line_height(px(20.))
                    // The unwritten rest holds its place, so nothing below
                    // moves while it is written.
                    .child(
                        gpui::StyledText::new(format!("{written}{rest}")).with_highlights([(
                            written.len()..written.len() + rest.len(),
                            gpui::HighlightStyle {
                                color: Some(theme.text.opacity(0.)),
                                ..Default::default()
                            },
                        )]),
                    ),
            )
            .child(
                div()
                    .text_size(text::SM)
                    .line_height(px(18.))
                    .text_color(theme.text_muted)
                    .child(a11y::text(
                        "assistant-privacy",
                        format!(
                            "Mail it works on is sent to {} under your own account, never to us. \
                             For summaries, drafts and sorting it has no tools: it only reads \
                             and writes text.{}",
                            which.company(),
                            if canvas {
                                " Canvas, the agent that acts on your mail, needs ChatGPT or \
                                 Claude Code."
                            } else {
                                " Canvas, the agent, can also look through your mail, and act on \
                                 it when you ask."
                            }
                        ),
                    )),
            )
            .into_any_element();
        (element, shown < count)
    }

    fn render_body(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::get(cx).clone();
        let now = motion::now(cx);
        let reduce = motion::prefs(cx).reduce_motion;
        let cards = self.cards();
        if !cards.is_empty() && self.shown_at.is_none() {
            self.shown_at = Some(now);
        }
        let mut moving = self.check.active(now);
        let mut body = div().flex().flex_col().gap(space::S2).w_full();
        if let Some(provider) = self.form {
            body = body.child(self.render_form(provider, &theme, cx));
        } else if cards.is_empty() {
            body = body.child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(space::S2)
                    .h(px(120.))
                    .text_color(theme.text_muted)
                    .child(a11y::text(
                        "assistant-looking",
                        format!("Looking for your AI accounts on {THIS}…"),
                    )),
            );
        } else {
            // The one that answered stays; the others are a click away.
            let only = self.connected().map(|_| self.cursor);
            for (ix, card) in cards.iter().enumerate() {
                if only.is_some_and(|only| only != ix) {
                    continue;
                }
                let arrival = arrival(self.shown_at, ix, now, reduce);
                moving |= arrival < 1.;
                body = body.child(self.render_card(ix, card, arrival, &theme, now, cx));
            }
        }
        match self.phase.clone() {
            Phase::Connected { which, hello } => {
                let (element, writing) = self.render_hello(which, &hello, &theme, now, reduce);
                moving |= writing;
                body = body.child(element).child(
                    div().flex().justify_center().child(
                        Button::new("assistant-other", "Choose another")
                            .ghost()
                            .small()
                            .on_click(cx.listener(|this, _, _, cx| this.forget(cx))),
                    ),
                );
            }
            Phase::Failed(message) => {
                body = body.child(
                    div()
                        .text_size(text::SM)
                        .line_height(px(18.))
                        .text_color(theme.danger)
                        .child(a11y::text("assistant-error", message)),
                );
            }
            _ => {}
        }
        if moving {
            window.request_animation_frame();
        }
        body.into_any_element()
    }
}

impl Render for AssistantSetup {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The key form went away while its field had the keyboard.
        if self.form.is_none() && self.typing(window, cx) {
            self.refocus(window, cx);
        }
        let body = self.render_body(window, cx);
        let root = div()
            .id("assistant-setup")
            .track_focus(&self.focus_handle)
            .w_full();
        if !self.dialog {
            return root
                .on_action(cx.listener(|this, _: &Cancel, window, cx| {
                    if !this.back(window, cx) {
                        cx.propagate();
                    }
                }))
                .child(body);
        }
        let connected = self.connected().is_some();
        root.key_context(context::MODAL)
            .on_action(cx.listener(|this, _: &Cancel, window, cx| {
                if !this.back(window, cx) {
                    cx.emit(DismissEvent);
                }
            }))
            .on_action(cx.listener(|this, _: &Confirm, window, cx| {
                this.press("enter", window, cx);
            }))
            .on_action(cx.listener(|this, _: &crate::keymap::SelectNext, _, cx| this.step(1, cx)))
            .on_action(cx.listener(|this, _: &crate::keymap::SelectPrev, _, cx| this.step(-1, cx)))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if !this.typing(window, cx)
                    && !event.keystroke.modifiers.modified()
                    && this.press(&event.keystroke.key, window, cx)
                {
                    cx.stop_propagation();
                }
            }))
            .child(
                ModalFrame::new()
                    .title("Choose your AI")
                    .width(px(480.))
                    .child(body)
                    .footer(
                        div()
                            .flex()
                            .flex_1()
                            .items_center()
                            .gap(space::S2)
                            .child(KeyHint::keys("up"))
                            .child(KeyHint::keys("down"))
                            .child(div().flex_1())
                            .child(
                                Button::new(
                                    "assistant-close",
                                    if connected { "Done" } else { "Close" },
                                )
                                .key(display_keys(if connected { "enter" } else { "escape" }))
                                .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumomail_ai::connect::ClaudeCode;

    fn titles(found: &Found) -> Vec<&'static str> {
        cards(found).iter().map(|card| card.title).collect()
    }

    #[test]
    fn what_is_ready_comes_first() {
        let none = Found::default();
        assert_eq!(
            titles(&none),
            ["ChatGPT", "Claude", "Google Gemini", "Another API key"]
        );
        assert!(cards(&none).iter().all(|card| !card.ready()));
        // Without Claude Code, Claude takes a key.
        assert!(matches!(
            cards(&none)[1].choice,
            Choice::Key { provider, any: false } if provider.id == "anthropic"
        ));

        let found = Found {
            codex: true,
            supergrok: true,
            claude: Some(ClaudeCode {
                program: "claude".into(),
                signed_in: true,
            }),
            ..Found::default()
        };
        assert_eq!(titles(&found)[..2], ["Claude", "SuperGrok"]);
        let codex = Found {
            codex: true,
            codex_signed_in: true,
            ..Found::default()
        };
        let card = &cards(&codex)[0];
        assert!(card.ready() && card.title == "ChatGPT");
        assert!(card.detail.contains("Codex is signed in"));
        let signed_out = Found {
            claude: Some(ClaudeCode {
                program: "claude".into(),
                signed_in: false,
            }),
            ..Found::default()
        };
        assert_eq!(
            cards(&signed_out)[1].choice,
            Choice::Account {
                which: Assistant::Claude,
                ready: false
            }
        );
    }

    #[test]
    fn a_choice_covers_the_assistant_the_channels_and_canvas() {
        let gemini = Assistant::Key(key_provider("gemini"));
        let mut config = AppConfig::default();
        choose(&mut config, Assistant::Claude);
        assert_eq!(config.ai.model, Some(Assistant::Claude.model()));
        assert_eq!(config.canvas.model, Some(Assistant::Claude.model()));
        let sorter = rumomail_ai::models::sorter(&config);
        assert_eq!(sorter, "roder/claude-code/claude-haiku-5-5");
        assert!(!config.channels.enabled, "sorting is asked for by itself");

        // The Canvas agent has a shell and gets no key.
        choose(&mut config, gemini);
        assert_eq!(config.ai.model, Some(gemini.model()));
        assert_eq!(config.canvas.model, Some(Assistant::ChatGpt.model()));
        choose(&mut config, Assistant::Claude);
        assert_eq!(config.canvas.model, Some(Assistant::Claude.model()));

        // A Canvas model of the user's own stays.
        config.canvas.model = Some("roder/openrouter/mine".into());
        choose(&mut config, Assistant::ChatGpt);
        assert_eq!(
            config.canvas.model.as_deref(),
            Some("roder/openrouter/mine")
        );
    }
}
