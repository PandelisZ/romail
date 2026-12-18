//! First-run screen, shown in place of the panes while there is no account.
//! Owner: accounts agent.
//!
//! Explains what Romail needs to sign in (your own Google OAuth client),
//! how to get one, and takes the client id and secret right here. Then
//! "Add Google account" (the `AddAccount` action) opens
//! [`crate::ui::accounts::AddAccountFlow`].
//!
//! Keyboard: `enter` starts (it moves to the client id field while no client
//! is configured, and adds an account once one is); `tab` moves between the
//! fields; `enter` in a field saves and starts the sign-in; `escape` leaves
//! the fields; `cmd-,` opens Settings.
//!
//! Entry point: [`Onboarding::new`].

use crate::keymap::{AddAccount, Cancel, OpenSettings, context, display_keys};
use crate::state::AppState;
use crate::theme::{Theme, space, text};
use crate::ui::accounts::{CONSOLE_URL, credential_steps, looks_like_client_id};
use crate::ui::components::{Button, Icon, IconName};
use crate::ui::settings::prefs;
use crate::ui::text_input::{TextField, TextInput, TextInputEvent};
use gpui::{
    App, Context, Entity, FocusHandle, Focusable, FontWeight, KeyDownEvent, Subscription, Window,
    div, prelude::*, px,
};

struct Fields {
    client_id: Entity<TextInput>,
    client_secret: Entity<TextInput>,
    _subscriptions: Vec<Subscription>,
}

pub struct Onboarding {
    focus_handle: FocusHandle,
    /// Created on first render (text inputs need a window).
    fields: Option<Fields>,
    problem: Option<String>,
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
            fields: None,
            problem: None,
            claimed_focus: false,
        }
    }

    pub fn is_configured(cx: &App) -> bool {
        AppState::get(cx).config.google.is_configured()
    }

    pub fn problem(&self) -> Option<&str> {
        self.problem.as_deref()
    }

    /// The client id field, once the screen has rendered.
    pub fn client_id_input(&self) -> Option<&Entity<TextInput>> {
        self.fields.as_ref().map(|fields| &fields.client_id)
    }

    pub fn client_secret_input(&self) -> Option<&Entity<TextInput>> {
        self.fields.as_ref().map(|fields| &fields.client_secret)
    }

    fn ensure_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.fields.is_some() {
            return;
        }
        let known = AppState::get(cx)
            .config
            .google
            .client_id
            .clone()
            .unwrap_or_default();
        let client_id = cx.new(|cx| {
            TextInput::single_line(window, cx)
                .placeholder("1234-abc.apps.googleusercontent.com")
                .with_text(known)
        });
        let client_secret = cx.new(|cx| {
            TextInput::single_line(window, cx)
                .placeholder("GOCSPX-…")
                .masked()
        });
        let subscriptions = [&client_id, &client_secret]
            .map(|input| {
                cx.subscribe_in(
                    input,
                    window,
                    |this, _, event: &TextInputEvent, window, cx| {
                        if matches!(event, TextInputEvent::Submitted) {
                            this.save_and_add(window, cx);
                        }
                    },
                )
            })
            .into();
        self.fields = Some(Fields {
            client_id,
            client_secret,
            _subscriptions: subscriptions,
        });
    }

    /// Save what was pasted, then start adding an account.
    fn save_and_add(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(fields) = &self.fields else {
            return;
        };
        let id = fields.client_id.read(cx).text().trim().to_owned();
        let secret = fields.client_secret.read(cx).text().trim().to_owned();
        if !looks_like_client_id(&id) {
            self.problem = Some("Paste the client ID from Google Cloud first.".to_owned());
            window.focus(&fields.client_id.focus_handle(cx), cx);
            cx.notify();
            return;
        }
        self.problem = None;
        prefs::update_config(cx, |config| {
            config.google.client_id = Some(id);
            if !secret.is_empty() {
                config.google.client_secret = Some(secret);
            }
        });
        fields.client_secret.update(cx, |input, cx| input.clear(cx));
        window.focus(&self.focus_handle, cx);
        window.dispatch_action(Box::new(AddAccount), cx);
        cx.notify();
    }

    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if Self::is_configured(cx) || AppState::get(cx).config.demo {
            window.dispatch_action(Box::new(AddAccount), cx);
        } else if let Some(fields) = &self.fields {
            window.focus(&fields.client_id.focus_handle(cx), cx);
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus_handle.is_focused(window) || event.keystroke.modifiers.modified() {
            return;
        }
        if event.keystroke.key == "enter" {
            self.start(window, cx);
            cx.stop_propagation();
        }
    }
}

impl Render for Onboarding {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_fields(window, cx);
        // First shown at launch, before anything on screen has the keyboard
        // (the shell focuses the list, which is not there without accounts).
        if !std::mem::replace(&mut self.claimed_focus, true)
            && window
                .focused(cx)
                .is_none_or(|focused| !focused.is_rendered(window))
        {
            window.focus(&self.focus_handle, cx);
        }
        let theme = Theme::get(cx).clone();
        let config = &AppState::get(cx).config;
        let configured = config.google.is_configured();
        let demo = config.demo;
        let fields = self.fields.as_ref().map(|fields| {
            div()
                .flex()
                .flex_col()
                .gap(space::S2)
                .child(TextField::new(&fields.client_id).label("Client ID"))
                .child(TextField::new(&fields.client_secret).label("Client secret"))
        });
        div()
            .id("onboarding")
            // Not `MailNav`: there is no mail to navigate yet.
            .key_context(context::ROOT)
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_action(cx.listener(|this, _: &Cancel, window, cx| {
                // `escape` in a field goes back to the screen.
                if !this.focus_handle.is_focused(window) {
                    window.focus(&this.focus_handle, cx);
                    cx.notify();
                }
            }))
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .bg(theme.background)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(space::S3)
                    .w(px(500.))
                    .child(Icon::new(IconName::Mail).size(px(32.)).color(theme.accent))
                    .child(
                        div()
                            .text_size(text::XL)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child("Welcome to Romail"),
                    )
                    .child(
                        div()
                            .text_size(text::BASE)
                            .text_color(theme.text_muted)
                            .child(
                                "Romail signs in to Gmail with OAuth in your browser and keeps \
                                 a cache of your mail on this Mac. It does not ship with Google \
                                 credentials: you connect it with an OAuth client of your own.",
                            ),
                    )
                    .when(!configured, |el| {
                        el.child(credential_steps(cx)).children(fields).child(
                            div()
                                .text_size(text::XS)
                                .text_color(theme.text_faint)
                                .child(
                                    "Saved in ~/Library/Application Support/Romail/config.toml \
                                     (readable only by you). You can also set \
                                     ROMAIL_GOOGLE_CLIENT_ID and ROMAIL_GOOGLE_CLIENT_SECRET, \
                                     or look around first with `romail --demo`.",
                                ),
                        )
                    })
                    .when(configured, |el| {
                        el.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(space::S2)
                                .text_size(text::SM)
                                .text_color(theme.success)
                                .child(
                                    Icon::new(IconName::Check)
                                        .size(px(14.))
                                        .color(theme.success),
                                )
                                .child("Google OAuth client configured. Add an account to begin."),
                        )
                    })
                    .when(demo, |el| {
                        el.child(
                            div()
                                .text_size(text::SM)
                                .text_color(theme.text_faint)
                                .child("Demo mode: signing in to Google is not available."),
                        )
                    })
                    .when_some(self.problem.clone(), |el, problem| {
                        el.child(
                            div()
                                .text_size(text::SM)
                                .text_color(theme.danger)
                                .child(problem),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(space::S2)
                            .pt(space::S2)
                            .child(
                                Button::new(
                                    "onboarding-add",
                                    if configured {
                                        "Add Google account"
                                    } else {
                                        "Save and add Google account"
                                    },
                                )
                                .primary()
                                .icon(IconName::Plus)
                                .key(display_keys("enter"))
                                .on_click(cx.listener(
                                    |this, _, window, cx| {
                                        if Self::is_configured(cx) {
                                            this.start(window, cx);
                                        } else {
                                            this.save_and_add(window, cx);
                                        }
                                    },
                                )),
                            )
                            .when(!configured, |el| {
                                el.child(
                                    Button::new("onboarding-console", "Open Google Cloud Console")
                                        .on_click(|_, _, cx| cx.open_url(CONSOLE_URL)),
                                )
                            })
                            .child(
                                Button::new("onboarding-settings", "Settings")
                                    .key(display_keys("cmd-,"))
                                    .action(Box::new(OpenSettings)),
                            ),
                    ),
            )
    }
}
