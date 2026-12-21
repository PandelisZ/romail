//! First-run screen, shown in place of the panes while there is no account.
//! Owner: settings & chrome.
//!
//! Three short pages (what RumoMail is, how an account is connected, how the
//! keyboard drives it), each with its illustration. Nothing has to be read:
//! `enter` on any page opens [`crate::ui::accounts::AddAccountFlow`], which
//! asks for an e-mail address and an app password. Google OAuth clients are
//! not mentioned here; that path lives under Advanced in the add-account
//! modal for those who want it.
//!
//! Keyboard: `enter` adds an account, `right` / `left` (or `tab` /
//! `shift-tab`, `l` / `h`) turn the pages, `cmd-,` opens Settings.
//!
//! Entry point: [`Onboarding::new`].

use crate::brand::{self, Illustration};
use crate::keymap::{self, AddAccount, OpenSettings, context, display_keys};
use crate::theme::{Theme, radius, space, text};
use crate::ui::a11y::{self, Accessible as _};
use crate::ui::components::{Button, KeyHint};
use crate::ui::settings::prefs;
use gpui::{
    App, Context, FocusHandle, Focusable, FontWeight, KeyDownEvent, Role, Window, div, prelude::*,
    px,
};

/// One page of the introduction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Welcome,
    Connect,
    Keyboard,
}

impl Step {
    pub const ALL: [Step; 3] = [Step::Welcome, Step::Connect, Step::Keyboard];

    pub fn illustration(self) -> Illustration {
        match self {
            Step::Welcome => Illustration::OnboardingWelcome,
            Step::Connect => Illustration::OnboardingConnect,
            Step::Keyboard => Illustration::OnboardingKeyboard,
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Step::Welcome => "Mail at the speed of your keyboard",
            Step::Connect => "Connect with an app password",
            Step::Keyboard => "Everything has a key",
        }
    }

    pub fn body(self) -> &'static str {
        match self {
            Step::Welcome => {
                "RumoMail is a native Gmail client for the Mac. All your accounts in one window, \
                 your mail kept on this Mac for instant search, and nothing that needs the mouse."
            }
            Step::Connect => {
                "Your address and a 16-letter app password from your Google account are all it \
                 takes. RumoMail stores the password in your Keychain and talks to Gmail over \
                 encrypted IMAP and SMTP. The next screen shows where to get one."
            }
            Step::Keyboard => {
                "Triage with single keys, jump anywhere with two, and find any command by name. \
                 Every shortcut can be changed in Settings."
            }
        }
    }
}

pub struct Onboarding {
    focus_handle: FocusHandle,
    step: Step,
    claimed_focus: bool,
}

impl Focusable for Onboarding {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Onboarding {
    pub fn new(cx: &mut Context<Self>) -> Self {
        prefs::install(cx);
        Self {
            focus_handle: cx.focus_handle(),
            step: Step::Welcome,
            claimed_focus: false,
        }
    }

    pub fn step(&self) -> Step {
        self.step
    }

    /// Turn the page (stops at both ends).
    pub fn turn(&mut self, delta: isize, cx: &mut Context<Self>) {
        let at = Step::ALL.iter().position(|s| *s == self.step).unwrap_or(0) as isize;
        let next = (at + delta).clamp(0, Step::ALL.len() as isize - 1) as usize;
        if Step::ALL[next] != self.step {
            self.step = Step::ALL[next];
            cx.notify();
        }
    }

    fn add_account(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.dispatch_action(Box::new(AddAccount), cx);
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        if modifiers.platform || modifiers.control || modifiers.alt {
            return;
        }
        match event.keystroke.key.as_str() {
            "enter" => self.add_account(window, cx),
            "right" | "l" => self.turn(1, cx),
            "left" | "h" => self.turn(-1, cx),
            "tab" if modifiers.shift => self.turn(-1, cx),
            "tab" => self.turn(1, cx),
            _ => return,
        }
        cx.stop_propagation();
    }
}

/// The keys the last page teaches, read from the keymap in effect.
fn taught_keys() -> Vec<(String, &'static str)> {
    [
        (
            keymap::hint::<keymap::ToggleCommandPalette>(),
            "Every command, by name",
        ),
        (keymap::hint::<keymap::Search>(), "Search all mail"),
        (keymap::hint::<keymap::Compose>(), "Write a message"),
        (keymap::hint::<keymap::Archive>(), "Archive"),
        (keymap::hint::<keymap::ShowHelp>(), "All shortcuts"),
    ]
    .into_iter()
    .filter(|(keys, _)| !keys.is_empty())
    .collect()
}

impl Render for Onboarding {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        // The screen takes the keyboard when it first appears, so `enter`
        // works without a click.
        if !std::mem::replace(&mut self.claimed_focus, true)
            && window
                .focused(cx)
                .is_none_or(|focused| !focused.is_rendered(window))
        {
            window.focus(&self.focus_handle, cx);
        }
        let step = self.step;
        let at = Step::ALL.iter().position(|s| *s == step).unwrap_or(0);
        let last = at + 1 == Step::ALL.len();
        div()
            .a11y(
                "onboarding",
                Role::Group,
                format!(
                    "Welcome, step {} of {}: {}. {}",
                    at + 1,
                    Step::ALL.len(),
                    step.title(),
                    step.body()
                ),
            )
            .key_context(context::ROOT)
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(space::S4)
            .bg(theme.background)
            .text_color(theme.text)
            // Decorative pictures: the meaning is in the text under them.
            .child(brand::wordmark_element(theme.dark, window))
            .child(step.illustration().element(theme.dark, window))
            .child(
                div()
                    .text_size(text::XL)
                    .font_weight(FontWeight::SEMIBOLD)
                    .a11y_heading("onboarding-title", 1, step.title())
                    .child(step.title()),
            )
            .child(
                div()
                    .max_w(px(520.))
                    .text_center()
                    .text_size(text::BASE)
                    .text_color(theme.text_muted)
                    .child(a11y::text("onboarding-body", step.body())),
            )
            .when(step == Step::Keyboard, |el| {
                el.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .justify_center()
                        .max_w(px(560.))
                        .gap(space::S3)
                        .children(taught_keys().into_iter().enumerate().map(
                            |(n, (keys, what))| {
                                div()
                                    .a11y_text(("onboarding-key", n), format!("{keys}: {what}"))
                                    .flex()
                                    .items_center()
                                    .gap(space::S2)
                                    .text_size(text::SM)
                                    .text_color(theme.text_muted)
                                    .child(KeyHint::new(keys))
                                    .child(what)
                            },
                        )),
                )
            })
            .child(div().flex().items_center().gap(space::S2).children(
                Step::ALL.iter().enumerate().map(|(index, _)| {
                    div()
                        .a11y(
                            ("onboarding-step", index),
                            Role::Button,
                            format!("Step {}", index + 1),
                        )
                        .aria_selected(index == at)
                        .size(px(7.))
                        .rounded(radius::FULL)
                        .bg(if index == at {
                            theme.accent
                        } else {
                            theme.border_strong
                        })
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.step = Step::ALL[index];
                            cx.notify();
                        }))
                }),
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(space::S2)
                    .when(at > 0, |el| {
                        el.child(
                            Button::new("onboarding-back", "Back")
                                .ghost()
                                .key(display_keys("left"))
                                .on_click(cx.listener(|this, _, _, cx| this.turn(-1, cx))),
                        )
                    })
                    .when(!last, |el| {
                        el.child(
                            Button::new("onboarding-next", "Next")
                                .key(display_keys("right"))
                                .on_click(cx.listener(|this, _, _, cx| this.turn(1, cx))),
                        )
                    })
                    .child(
                        Button::new("onboarding-add", "Add your account")
                            .primary()
                            .key(display_keys("enter"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.add_account(window, cx);
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(space::S2)
                    .text_size(text::XS)
                    .text_color(theme.text_faint)
                    .child("Settings")
                    .child(KeyHint::new(keymap::hint::<OpenSettings>()).subtle()),
            )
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
    fn every_page_has_its_own_picture() {
        let pictures: Vec<_> = Step::ALL.iter().map(|s| s.illustration()).collect();
        assert_eq!(
            pictures,
            [
                Illustration::OnboardingWelcome,
                Illustration::OnboardingConnect,
                Illustration::OnboardingKeyboard
            ]
        );
    }
}
