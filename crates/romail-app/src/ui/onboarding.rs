//! First-run screen, shown in place of the panes while there is no account.
//! Owner: accounts agent.
//!
//! **Baseline (shell):** explains what is needed and offers "Add Google
//! account" (the `AddAccount` action, which opens
//! [`crate::ui::accounts::AddAccountFlow`]) and Settings. Left for the
//! owner: entering the OAuth client id/secret right here, progress of the
//! first sync.
//!
//! Entry point: [`Onboarding::new`].

use crate::keymap::{AddAccount, OpenSettings, context, display_keys};
use crate::theme::{Theme, space, text};
use crate::ui::components::{Button, Icon, IconName};
use gpui::{App, Context, FocusHandle, Focusable, FontWeight, Window, div, prelude::*, px};

pub struct Onboarding {
    focus_handle: FocusHandle,
}

impl Focusable for Onboarding {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Onboarding {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
        }
    }
}

impl Render for Onboarding {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        div()
            .id("onboarding")
            // Not `MailNav`: there is no mail to navigate yet.
            .key_context(context::ROOT)
            .track_focus(&self.focus_handle)
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(space::S4)
            .bg(theme.background)
            .child(Icon::new(IconName::Mail).size(px(36.)).color(theme.accent))
            .child(
                div()
                    .text_size(text::XL)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .child("Welcome to Romail"),
            )
            .child(
                div()
                    .max_w(px(420.))
                    .text_size(text::BASE)
                    .text_color(theme.text_muted)
                    .child(
                        "Add a Google account to get started. Romail signs in with OAuth in \
                         your browser and keeps a local cache of your mail on this Mac. You \
                         need your own Google OAuth client id, set in Settings, in \
                         config.toml, or through ROMAIL_GOOGLE_CLIENT_ID.",
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap(space::S2)
                    .pt(space::S2)
                    .child(
                        Button::new("onboarding-add", "Add Google account")
                            .primary()
                            .icon(IconName::Plus)
                            .action(Box::new(AddAccount)),
                    )
                    .child(
                        Button::new("onboarding-settings", "Settings")
                            .key(display_keys("cmd-,"))
                            .action(Box::new(OpenSettings)),
                    ),
            )
    }
}
