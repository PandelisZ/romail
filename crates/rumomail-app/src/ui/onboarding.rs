//! First-run screen, shown in place of the panes while there is no account.
//! Owner: settings & chrome.
//!
//! The app icon's paper envelope opens, then goes along through a few pages:
//! choose an AI, sort mail into channels, try the keys, add the account. The
//! screen leaves by itself when the account is there. Nothing has to be read
//! or waited for: every page can be left at once, and nothing on them is
//! needed to use the app.
//!
//! Google OAuth clients are not mentioned here; that path lives under
//! Advanced in the add-account modal for those who want it.
//!
//! Keyboard: `enter` does what the page is for, `right` / `left` (or `tab` /
//! `shift-tab`, `l` / `h`) turn the pages, `cmd-,` opens Settings.
//!
//! Entry point: [`Onboarding::new`].

use crate::brand;
use crate::integration::cloud;
use crate::keymap::{self, AddAccount, context, display_keys};
use crate::state::AppState;
use crate::theme::{Theme, radius, space, text};
use crate::ui::a11y::{self, Accessible as _};
use crate::ui::assistant_setup::{AssistantSetup, SetupEvent, arrival};
use crate::ui::components::Button;
use crate::ui::components::motion::{self, Animated, Easing, Pulse, SpringConfig, lerp};
use crate::ui::settings::prefs;
use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable, FontWeight, KeyDownEvent, Role,
    ScrollHandle, Subscription, Window, div, prelude::*, px,
};
use rumomail_core::Timestamp;
use scenes::{Practice, Sorting, Task};
use std::time::{Duration, Instant};

mod envelope;
mod scenes;

/// One page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Welcome,
    Assistant,
    /// Only with an AI, which does the sorting.
    Channels,
    Keyboard,
    Connect,
}

impl Step {
    pub const ALL: [Step; 5] = [
        Step::Welcome,
        Step::Assistant,
        Step::Channels,
        Step::Keyboard,
        Step::Connect,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Step::Welcome => "Mail at the speed of your keyboard",
            Step::Assistant => "Bring your own AI",
            Step::Channels => "Your Inbox, in channels",
            Step::Keyboard => "Everything has a key",
            Step::Connect => "Now, your mail",
        }
    }

    pub fn body(self) -> &'static str {
        match self {
            Step::Welcome => {
                "All your accounts in one window, your mail kept on this computer for instant \
                 search, and nothing that needs the mouse. Setting up takes about a minute."
            }
            Step::Assistant => {
                "It sums up long threads, drafts replies and finds mail. Use an account you \
                 already have."
            }
            Step::Channels => {
                "New mail lands in channels like in a team chat. Your Inbox stays as it is, and \
                 you can add your own channels."
            }
            Step::Keyboard => "Go on, try these three on this little inbox.",
            Step::Connect => {
                "Your address and an app password are all it takes. RumoMail keeps the password \
                 in your system's keychain; the next screen shows where to get one. Already use \
                 RumoMail on another computer? Sign in and bring your setup along."
            }
        }
    }

    /// About how tall the page is below the envelope.
    fn height(self) -> f32 {
        match self {
            Step::Welcome | Step::Connect => 130.,
            Step::Assistant => 400.,
            Step::Channels => 330.,
            Step::Keyboard => 310.,
        }
    }

    /// How wide the envelope is where there is room, and whether it is open.
    fn envelope(self) -> (f32, bool) {
        match self {
            Step::Welcome => (276., true),
            Step::Assistant => (92., true),
            Step::Channels => (120., true),
            Step::Keyboard => (112., true),
            Step::Connect => (250., false),
        }
    }
}

/// Height of the row of buttons at the bottom.
const FOOTER: f32 = 92.;
const GAP: f32 = 26.;
const WIDTH: f32 = 480.;
/// The welcome: when the flap opens and the letter comes out.
const OPENS: Duration = Duration::from_millis(480);
const RISES: Duration = Duration::from_millis(800);
/// How long the screen takes to give way to the mail.
const LEAVING: Duration = Duration::from_millis(620);

/// Which mail is sorted into channels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sort {
    Off,
    New,
    All,
}

const SORTS: [(Sort, &str, &str); 3] = [
    (Sort::New, "New mail", "From now on"),
    (Sort::All, "All of my Inbox", "Uses more of your plan"),
    (Sort::Off, "Not now", "Set it up later"),
];

pub struct Onboarding {
    focus_handle: FocusHandle,
    step: Step,
    claimed_focus: bool,
    assistant: Entity<AssistantSetup>,
    sort: Sort,
    envelope: envelope::Envelope,
    sorting: Sorting,
    practice: Practice,
    dots: [Animated; Step::ALL.len()],
    /// When the page came up, and which way it was turned.
    turned_at: Option<Instant>,
    direction: f32,
    leaving: Pulse,
    scroll: ScrollHandle,
    _subscription: Subscription,
}

impl Focusable for Onboarding {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Onboarding {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        prefs::install(cx);
        let assistant = cx.new(|cx| AssistantSetup::new(false, window, cx));
        let subscription = cx.subscribe_in(
            &assistant,
            window,
            |this, _, event: &SetupEvent, window, cx| match event {
                SetupEvent::Connected => {
                    this.envelope.nudge(-420., motion::now(cx));
                    window.focus(&this.focus_handle, cx);
                    cx.notify();
                }
                SetupEvent::Continue => this.turn(1, window, cx),
            },
        );
        Self {
            focus_handle: cx.focus_handle(),
            step: Step::Welcome,
            claimed_focus: false,
            assistant,
            sort: Sort::Off,
            envelope: envelope::Envelope::new(),
            sorting: Sorting::new(),
            practice: Practice::new(),
            dots: [Animated::new(0., SpringConfig::SNAPPY); Step::ALL.len()],
            turned_at: None,
            direction: 1.,
            leaving: Pulse::new(LEAVING),
            scroll: ScrollHandle::new(),
            _subscription: subscription,
        }
    }

    pub fn step(&self) -> Step {
        self.step
    }

    pub fn assistant(&self) -> &Entity<AssistantSetup> {
        &self.assistant
    }

    /// The pages there are: channels need an AI.
    pub fn steps(&self, cx: &App) -> Vec<Step> {
        let connected = self.assistant.read(cx).connected().is_some();
        Step::ALL
            .into_iter()
            .filter(|step| *step != Step::Channels || connected || self.step == *step)
            .collect()
    }

    /// Whether a mail pane, dialog or field other than this screen's own has
    /// the keyboard is for the shell to say; this is whether we have it.
    pub fn has_focus(&self, window: &Window, cx: &App) -> bool {
        self.focus_handle.contains_focused(window, cx)
    }

    /// Turn the page (stops at both ends).
    pub fn turn(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let steps = self.steps(cx);
        let at = steps.iter().position(|s| *s == self.step).unwrap_or(0);
        let next = at.saturating_add_signed(delta).min(steps.len() - 1);
        self.go(steps[next], window, cx);
    }

    fn go(&mut self, step: Step, window: &mut Window, cx: &mut Context<Self>) {
        if step == self.step {
            return;
        }
        let place = |step| Step::ALL.iter().position(|s| *s == step);
        self.direction = if place(step) > place(self.step) {
            1.
        } else {
            -1.
        };
        self.step = step;
        self.scroll.set_offset(Default::default());
        let now = motion::now(cx);
        self.turned_at = Some(now);
        match step {
            Step::Assistant => self.assistant.update(cx, AssistantSetup::look),
            Step::Channels => self.sorting.play(now),
            _ => {}
        }
        window.focus(&self.focus_handle, cx);
        a11y::announce(step.title(), cx);
        cx.notify();
    }

    /// The account is there: open the envelope once more and fade.
    pub fn leave(&mut self, cx: &mut Context<Self>) {
        // Never shown (the app started with accounts): nothing to fade.
        if self.claimed_focus {
            let now = motion::now(cx);
            self.leaving.trigger(now, motion::prefs(cx).reduce_motion);
            cx.notify();
        }
    }

    pub fn is_leaving(&self, cx: &App) -> bool {
        self.leaving.active(motion::now(cx))
    }

    fn add_account(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.dispatch_action(Box::new(AddAccount), cx);
    }

    /// No AI: RumoMail then asks none, not even one it finds signed in.
    fn without_assistant(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        prefs::update_config(cx, |config| config.ai.enabled = false);
        self.turn(1, window, cx);
    }

    fn set_sort(&mut self, sort: Sort, cx: &mut Context<Self>) {
        self.sort = sort;
        prefs::update_config(cx, |config| {
            config.channels.enabled = sort != Sort::Off;
            config.channels.read_text = sort != Sort::Off;
            config.channels.since = (sort == Sort::New).then(Timestamp::now);
        });
        if sort != Sort::Off {
            self.sorting.play(motion::now(cx));
        }
        cx.notify();
    }

    /// What `enter` and the main button do.
    fn act(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.step {
            Step::Assistant => {
                self.assistant
                    .update(cx, |setup, cx| setup.press("enter", window, cx));
            }
            Step::Connect => self.add_account(window, cx),
            _ => self.turn(1, window, cx),
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        if modifiers.platform
            || modifiers.control
            || modifiers.alt
            || self.assistant.read(cx).typing(window, cx)
        {
            return;
        }
        let key = event.keystroke.key.as_str();
        match key {
            "enter" => self.act(window, cx),
            "right" | "l" => self.turn(1, window, cx),
            "left" | "h" => self.turn(-1, window, cx),
            "tab" if modifiers.shift => self.turn(-1, window, cx),
            "tab" => self.turn(1, window, cx),
            _ if !self.page_key(key, window, cx) => return,
            _ => {}
        }
        cx.stop_propagation();
    }

    /// Keys only one page knows.
    fn page_key(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        match self.step {
            Step::Assistant => {
                let used = self
                    .assistant
                    .update(cx, |setup, cx| setup.press(key, window, cx));
                // Where the page is cut off, keep the chosen card in it: the
                // first shows the top, the last the bottom.
                let setup = self.assistant.read(cx);
                let last = setup.cards().len().saturating_sub(1).max(1);
                let at = setup.cursor() as f32 / last as f32;
                let y = -self.scroll.max_offset().y * at;
                self.scroll.set_offset(gpui::point(px(0.), y));
                used
            }
            Step::Channels => {
                let at = SORTS.iter().position(|(sort, ..)| *sort == self.sort);
                let at = at.unwrap_or(0);
                let next = match key {
                    "down" | "j" => (at + 1).min(SORTS.len() - 1),
                    "up" | "k" => at.saturating_sub(1),
                    _ => return false,
                };
                if next != at {
                    self.set_sort(SORTS[next].0, cx);
                }
                true
            }
            Step::Keyboard => {
                let now = motion::now(cx);
                match self.practice.press(key, now) {
                    // It lands in the envelope above.
                    Some(Task::Archive) => self.envelope.nudge(260., now),
                    Some(_) => {}
                    None => return false,
                }
                cx.notify();
                true
            }
            // `s` signs in to RumoMail, `escape` stops waiting for it.
            Step::Connect => match key {
                "s" => {
                    cloud::sign_in(cx);
                    true
                }
                "escape" if cloud::signing_in(cx) => {
                    cloud::cancel(cx);
                    true
                }
                _ => false,
            },
            Step::Welcome => false,
        }
    }

    /// The text of the page, which follows the RumoMail account on the last.
    fn body(&self, cx: &App) -> String {
        if self.step != Step::Connect {
            return self.step.body().to_owned();
        }
        if cloud::signing_in(cx) {
            return "Go on in your browser. Your mail accounts, settings, labels and channels \
                    come from your other computer; each account then needs its password once."
                .to_owned();
        }
        match cloud::status(cx).email {
            Some(email) => format!(
                "You are signed in as {email}. Mail accounts from your other computers show up \
                 here; if there are none yet, add your first one."
            ),
            None => self.step.body().to_owned(),
        }
    }
}

// ---- drawing ----

/// Where things are on a page `height` tall: the envelope, and the top of
/// what is under it.
fn layout(step: Step, height: f32) -> (envelope::Pose, f32) {
    let (most, open) = step.envelope();
    let room = (height - FOOTER).max(0.);
    let width = envelope::fitting(most, open, room - step.height() - GAP - 8.);
    let tall = width * (envelope::BODY + envelope::above(open));
    let gap = if width > 0. { GAP } else { 0. };
    let top = ((room - tall - gap - step.height()) / 2.).max(8.);
    let pose = envelope::Pose {
        y: top + width * envelope::above(open),
        width,
        open: if open { 1. } else { 0. },
        letter: match step {
            Step::Welcome => 1.,
            Step::Connect => 0.,
            _ => 0.55,
        },
    };
    (pose, top + tall + gap)
}

impl Onboarding {
    fn render_text(
        &self,
        arrive: &dyn Fn(usize) -> (f32, f32),
        theme: &Theme,
        cx: &App,
    ) -> [AnyElement; 2] {
        let step = self.step;
        let (title, title_x) = arrive(0);
        let (body, body_x) = arrive(1);
        let large = matches!(step, Step::Welcome | Step::Connect);
        [
            div()
                .a11y_heading("onboarding-title", 1, step.title())
                .relative()
                .left(px(title_x))
                .opacity(title)
                .text_center()
                .text_size(if large { px(26.) } else { text::XL })
                .line_height(if large { px(32.) } else { px(26.) })
                .font_weight(FontWeight::SEMIBOLD)
                .child(step.title())
                .into_any_element(),
            div()
                .relative()
                .left(px(body_x))
                .opacity(body)
                .max_w(px(440.))
                .text_center()
                .text_size(text::BODY)
                .line_height(px(20.))
                .text_color(theme.text_muted)
                .child(a11y::text("onboarding-body", self.body(cx)))
                .into_any_element(),
        ]
    }

    fn render_sorts(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex()
            .w_full()
            .gap(space::S2)
            .children(
                SORTS
                    .into_iter()
                    .enumerate()
                    .map(|(ix, (sort, name, about))| {
                        let active = self.sort == sort;
                        div()
                            .a11y(
                                ("onboarding-sort", ix),
                                Role::RadioButton,
                                format!("{name}. {about}"),
                            )
                            .debug_selector(move || format!("onboarding-sort-{ix}"))
                            .aria_toggled(if active {
                                gpui::Toggled::True
                            } else {
                                gpui::Toggled::False
                            })
                            .flex_1()
                            .flex_basis(px(0.))
                            .flex()
                            .flex_col()
                            .px(space::S3)
                            .py(space::S2)
                            .rounded(radius::LG)
                            .border_1()
                            .border_color(if active { theme.accent } else { theme.border })
                            .bg(if active {
                                theme.selection
                            } else {
                                theme.control_fill
                            })
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| this.set_sort(sort, cx)))
                            .child(
                                div()
                                    .text_size(text::BASE)
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(name),
                            )
                            .child(
                                div()
                                    .text_size(text::SM)
                                    .text_color(theme.text_muted)
                                    .child(about),
                            )
                    }),
            )
            .into_any_element()
    }

    /// What is under the envelope.
    fn render_page(
        &mut self,
        width: f32,
        now: Instant,
        reduce: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let (since, direction) = (self.turned_at, self.direction);
        let arrive = move |ix: usize| {
            let t = arrival(since, ix, now, reduce);
            (t, lerp(36. * direction, 0., t))
        };
        let slide = |ix: usize, el: AnyElement| {
            let (t, x) = arrive(ix);
            div()
                .relative()
                .left(px(x))
                .opacity(t)
                .w_full()
                .flex()
                .justify_center()
                .child(el)
                .into_any_element()
        };
        let [title, body] = self.render_text(&arrive, theme, cx);
        match self.step {
            Step::Welcome | Step::Connect => vec![title, body],
            Step::Assistant => {
                vec![
                    title,
                    body,
                    slide(2, self.assistant.clone().into_any_element()),
                ]
            }
            Step::Channels => {
                let model = rumomail_ai::models::sorter(&AppState::get(cx).config);
                let (model, company) = rumomail_ai::models::sorter_name(Some(&model));
                let sorts = self.render_sorts(theme, cx);
                let note = div()
                    .w_full()
                    .text_center()
                    .text_size(text::SM)
                    .line_height(px(18.))
                    .text_color(theme.text_muted)
                    .child(a11y::text(
                        "onboarding-channels-note",
                        format!(
                            "{model} does the sorting. {company} is sent the sender, subject and \
                             text of the mail it sorts, without pictures and attachments. Mail \
                             RumoMail recognises as carrying a one-time code is not sent."
                        ),
                    ));
                vec![
                    self.sorting.render_chips(width, now, reduce, theme),
                    title,
                    body,
                    slide(2, sorts),
                    slide(3, note.into_any_element()),
                ]
            }
            Step::Keyboard => {
                let list = self.practice.render(width, now, reduce, theme);
                let tasks = if self.practice.finished() {
                    div()
                        .text_size(text::SM)
                        .text_color(theme.text_muted)
                        .child(a11y::text(
                            "onboarding-practised",
                            format!(
                                "You have it. {} finds every other command by name.",
                                keymap::hint::<keymap::ToggleCommandPalette>()
                            ),
                        ))
                        .into_any_element()
                } else {
                    self.practice.render_tasks(theme)
                };
                vec![title, body, slide(2, list), slide(3, tasks)]
            }
        }
    }

    fn render_footer(
        &mut self,
        now: Instant,
        reduce: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> (AnyElement, bool) {
        let steps = self.steps(cx);
        let at = steps.iter().position(|s| *s == self.step).unwrap_or(0);
        let mut moving = false;
        for (step, dot) in Step::ALL.iter().zip(&mut self.dots) {
            dot.set_target(if *step == self.step { 1. } else { 0. }, now);
            moving |= dot.advance(now, reduce);
        }
        let dots: Vec<f32> = steps
            .iter()
            .filter_map(|step| Step::ALL.iter().position(|s| s == step))
            .map(|ix| self.dots[ix].value())
            .collect();
        let setup = self.assistant.read(cx);
        let (connected, busy, form) = (
            setup.connected().is_some(),
            setup.busy(),
            setup.form().is_some(),
        );
        let choosing = self.step == Step::Assistant && !connected;
        // Nothing to use before the accounts are listed.
        let looking = choosing && setup.cards().is_empty();
        let label = match self.step {
            Step::Welcome => "Get started",
            Step::Assistant if !connected => "Use this one",
            Step::Connect => "Add your account",
            _ => "Continue",
        };
        let footer = div()
            .absolute()
            .bottom_0()
            .left_0()
            .w_full()
            .h(px(FOOTER))
            .flex()
            .flex_col()
            .items_center()
            .gap(space::S4)
            .pt(space::S2)
            .bg(theme.background)
            .child(
                div().flex().items_center().gap(space::S2).children(
                    steps
                        .into_iter()
                        .zip(dots)
                        .enumerate()
                        .map(|(ix, (step, lit))| {
                            div()
                                .a11y(
                                    ("onboarding-step", ix),
                                    Role::Button,
                                    format!("Step {}: {}", ix + 1, step.title()),
                                )
                                .aria_selected(ix == at)
                                .h(px(7.))
                                .w(px(lerp(7., 22., lit.clamp(0., 1.2))))
                                .rounded(radius::FULL)
                                .bg(if ix == at {
                                    theme.accent
                                } else {
                                    theme.border_strong
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.go(step, window, cx);
                                }))
                        }),
                ),
            )
            // The key form has buttons of its own.
            .when(!(choosing && form), |el| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(space::S2)
                        .when(at > 0, |el| {
                            el.child(
                                Button::new("onboarding-back", "Back")
                                    .ghost()
                                    .key(display_keys("left"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.turn(-1, window, cx);
                                    })),
                            )
                        })
                        .when(self.step == Step::Welcome, |el| {
                            el.child(
                                Button::new("onboarding-skip", "Go straight to my account")
                                    .ghost()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.go(Step::Connect, window, cx);
                                    })),
                            )
                        })
                        .when(self.step == Step::Connect, |el| {
                            if cloud::signing_in(cx) {
                                el.child(
                                    Button::new("onboarding-sync-stop", "Stop waiting")
                                        .ghost()
                                        .key(display_keys("escape"))
                                        .on_click(cx.listener(|_, _, _, cx| cloud::cancel(cx))),
                                )
                            } else if cloud::status(cx).email.is_none() {
                                el.child(
                                    Button::new("onboarding-sync", "Sign in to RumoMail")
                                        .ghost()
                                        .key(display_keys("s"))
                                        .on_click(cx.listener(|_, _, _, cx| cloud::sign_in(cx))),
                                )
                            } else {
                                el
                            }
                        })
                        .when(choosing && !busy, |el| {
                            el.child(
                                Button::new("onboarding-no-ai", "Go without AI")
                                    .ghost()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.without_assistant(window, cx);
                                    })),
                            )
                        })
                        .when(!looking, |el| {
                            el.child(if choosing && busy {
                                Button::new("onboarding-stop", "Stop")
                                    .key(display_keys("escape"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.assistant.update(cx, |setup, cx| {
                                            setup.back(window, cx);
                                        });
                                    }))
                            } else {
                                Button::new("onboarding-next", label)
                                    .primary()
                                    .key(display_keys("enter"))
                                    .on_click(
                                        cx.listener(|this, _, window, cx| this.act(window, cx)),
                                    )
                            })
                        }),
                )
            })
            .into_any_element();
        (footer, moving)
    }

    /// The last look at the screen, over the mail that is there now.
    pub fn render_leaving(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::get(cx).clone();
        let now = motion::now(cx);
        let Some(t) = self.leaving.progress(now) else {
            return div().into_any_element();
        };
        window.request_animation_frame();
        let mut pose = layout(Step::Connect, page_height(window, &theme)).0;
        pose.open = 1.;
        pose.letter = 1.;
        pose.y += 40.;
        pose.width *= 1.12;
        self.envelope.move_to(pose, now);
        self.envelope.advance(now, false);
        let center = f32::from(window.viewport_size().width) / 2.;
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .opacity(1. - Easing::EaseInOut.apply(((t - 0.35) / 0.65).max(0.)))
            .bg(theme.background)
            .child(self.envelope.render(center, &theme))
            .into_any_element()
    }
}

/// The window without its title row and status bar.
fn page_height(window: &Window, theme: &Theme) -> f32 {
    f32::from(window.viewport_size().height - theme.titlebar_height - theme.statusbar_height)
}

impl Render for Onboarding {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let now = motion::now(cx);
        let reduce = motion::prefs(cx).reduce_motion;
        // The screen takes the keyboard when it first appears, so `enter`
        // works without a click.
        if !std::mem::replace(&mut self.claimed_focus, true) {
            self.turned_at = Some(now);
            if window
                .focused(cx)
                .is_none_or(|focused| !focused.is_rendered(window))
            {
                window.focus(&self.focus_handle, cx);
            }
        }

        let viewport = window.viewport_size();
        let page_width = f32::from(viewport.width);
        let width = (page_width - 48.).min(WIDTH);
        let left = (page_width - width) / 2.;
        let (mut pose, top) = layout(self.step, page_height(window, &theme));
        let shown = self
            .turned_at
            .map_or(Duration::MAX, |at| now.saturating_duration_since(at));
        // The flap waits for the envelope to arrive, the letter for the flap;
        // on the last page the letter goes in before the flap shuts.
        // On the first page they count from when the envelope itself is there.
        let shown = match (self.step, self.envelope.placed()) {
            (Step::Welcome, Some(at)) => shown.min(now.saturating_duration_since(at)),
            (Step::Welcome, None) => Duration::ZERO,
            _ => shown,
        };
        let waiting = !reduce && shown < motion::scaled(RISES);
        if waiting {
            let opened = shown >= motion::scaled(OPENS);
            match self.step {
                Step::Welcome => {
                    pose.letter = 0.;
                    pose.open = if opened { 1. } else { 0. };
                }
                Step::Connect if !opened => pose.open = 1.,
                _ => {}
            }
        }
        if self.envelope.placed().is_some() || envelope::Envelope::ready(window, cx) {
            self.envelope.move_to(pose, now);
        }

        let mut moving = waiting || shown < motion::scaled(Duration::from_millis(900));
        moving |= self.envelope.advance(now, reduce);
        moving |= self.practice.advance(now, reduce);
        moving |= self.step == Step::Channels && self.sorting.moving(now, reduce);

        let steps = self.steps(cx);
        let at = steps.iter().position(|s| *s == self.step).unwrap_or(0);
        let label = format!(
            "Welcome, step {} of {}: {}. {}",
            at + 1,
            steps.len(),
            self.step.title(),
            self.step.body()
        );
        let letters = if self.step == Step::Channels && !reduce {
            let it = self.envelope.pose();
            self.sorting
                .render_letters((page_width / 2., it.y), left, top, width, now, &theme)
        } else {
            Vec::new()
        };
        let page = self.render_page(width, now, reduce, &theme, cx);
        let (footer, dots_moving) = self.render_footer(now, reduce, &theme, cx);
        if (moving || dots_moving) && !reduce {
            window.request_animation_frame();
        }
        div()
            .a11y("onboarding", Role::Group, label)
            .key_context(context::ROOT)
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(theme.background)
            .text_color(theme.text)
            .child(self.envelope.render(page_width / 2., &theme))
            .child(
                div()
                    .id("onboarding-page")
                    .absolute()
                    .top(px(top))
                    .bottom(px(FOOTER))
                    .left(px(left))
                    .w(px(width))
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(space::S4)
                            .pb(space::S4)
                            .children(page),
                    ),
            )
            .children(letters)
            .child(footer)
            // The name, quietly, where a title would be.
            .when(self.step == Step::Welcome, |el| {
                let (shown, _) = (arrival(self.turned_at, 4, now, reduce), ());
                el.child(
                    div()
                        .absolute()
                        .top(px(4.))
                        .left_0()
                        .w_full()
                        .flex()
                        .justify_center()
                        .opacity(shown)
                        .child(brand::wordmark_element(theme.dark, window)),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_introduction_never_asks_for_an_oauth_client() {
        for step in Step::ALL {
            let text = format!("{} {}", step.title(), step.body()).to_lowercase();
            for word in ["oauth", "client id", "client secret", "cloud console"] {
                assert!(!text.contains(word), "{step:?} mentions {word}");
            }
        }
        assert!(Step::Connect.body().contains("app password"));
    }

    #[test]
    fn every_page_fits_above_the_buttons_and_small_windows_drop_the_envelope() {
        for step in Step::ALL {
            for height in [320., 500., 640., 730., 1200.] {
                let (pose, top) = layout(step, height);
                assert!(top >= 8., "{step:?} at {height}");
                assert!(pose.y + pose.width * envelope::BODY <= top + 0.5);
                if pose.width > 0. {
                    assert!(
                        top + step.height() <= height - FOOTER + 0.5,
                        "{step:?} at {height}: the envelope takes the page's room"
                    );
                }
            }
            assert_eq!(layout(step, 230.).0.width, 0., "{step:?}");
            assert!(layout(step, 760.).0.width > 60., "{step:?}");
        }
    }
}
