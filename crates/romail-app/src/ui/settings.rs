//! Settings (`cmd-,`). Owner: accounts agent.
//!
//! **Baseline (shell):** appearance (system / light / dark, persisted),
//! the account list with "remove", whether a Google OAuth client is
//! configured, AI availability and cache statistics (read off the UI
//! thread).
//!
//! Left for the owner: editing the OAuth client id/secret and writing
//! `config.toml`, account display name / signature / colour, sync interval,
//! AI model and on/off switch, a "clear local cache" button.
//!
//! Entry point: [`Settings::new`].

use crate::keymap::AddAccount;
use crate::persist;
use crate::state::{AppState, Mailbox};
use crate::theme::{Theme, ThemeMode, radius, space, text};
use crate::ui::components::toast::{self, Toast};
use crate::ui::components::{Avatar, Button, IconName, ModalFrame};
use gpui::{
    AnyElement, App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    FontWeight, SharedString, Subscription, Window, div, prelude::*, px,
};
use romail_core::AccountId;
use romail_core::ai::AiStatus;
use romail_core::store::StoreStats;

/// Change the theme mode everywhere and remember it.
pub fn set_theme_mode(mode: ThemeMode, cx: &mut App) {
    Theme::set_mode(mode, cx);
    persist::update(cx, |state| state.theme = Some(mode.as_config().to_owned()));
    cx.refresh_windows();
}

pub struct Settings {
    focus_handle: FocusHandle,
    mailbox: Entity<Mailbox>,
    stats: Option<StoreStats>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DismissEvent> for Settings {}

impl Focusable for Settings {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Settings {
    pub fn new(_window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mailbox = AppState::mailbox(cx);
        let subscription = cx.observe(&mailbox, |_, _, cx| cx.notify());
        let store = AppState::store(cx);
        cx.spawn(async move |this, cx| {
            let stats = cx.background_spawn(async move { store.stats() }).await;
            this.update(cx, |this, cx| {
                this.stats = stats.ok();
                cx.notify();
            })
            .ok();
        })
        .detach();
        Self {
            focus_handle: cx.focus_handle(),
            mailbox,
            stats: None,
            _subscriptions: vec![subscription],
        }
    }

    fn remove_account(&mut self, account: AccountId, cx: &mut Context<Self>) {
        let service = AppState::service(cx);
        cx.spawn(async move |_this, cx| {
            let result = cx
                .background_spawn(async move { service.remove_account(account) })
                .await;
            cx.update(|cx| match result {
                Ok(()) => toast::show(Toast::new("Account removed"), cx),
                Err(error) => toast::show(
                    Toast::error(format!("Could not remove the account: {error}")),
                    cx,
                ),
            });
        })
        .detach();
    }

    fn section(title: &'static str, cx: &App) -> gpui::Div {
        let theme = Theme::get(cx);
        div().flex().flex_col().gap(space::S2).child(
            div()
                .text_size(text::XS)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text_faint)
                .child(title.to_uppercase()),
        )
    }

    fn line(label: &'static str, value: impl Into<SharedString>, cx: &App) -> AnyElement {
        let theme = Theme::get(cx);
        div()
            .flex()
            .justify_between()
            .gap(space::S4)
            .text_size(text::BASE)
            .child(div().flex_none().text_color(theme.text_muted).child(label))
            .child(div().min_w_0().text_color(theme.text).child(value.into()))
            .into_any_element()
    }
}

impl Render for Settings {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let mode = theme.mode;
        let state = AppState::get(cx);
        let google = if state.config.google.is_configured() {
            "OAuth client configured"
        } else {
            "No OAuth client id (config.toml or ROMAIL_GOOGLE_CLIENT_ID)"
        };
        let demo = state.config.demo;
        let mailbox = self.mailbox.read(cx);
        let ai = match mailbox.ai_status() {
            None => "Checking…".to_owned(),
            Some(AiStatus::Available { version }) => format!("Roder available ({version})"),
            Some(AiStatus::Disabled) => "Turned off".to_owned(),
            Some(AiStatus::Unavailable { message }) => message.clone(),
        };
        let accounts: Vec<AnyElement> = mailbox
            .accounts()
            .iter()
            .map(|account| {
                let id = account.id;
                div()
                    .flex()
                    .items_center()
                    .gap(space::S3)
                    .h(px(36.))
                    .px(space::S2)
                    .rounded(radius::MD)
                    .border_1()
                    .border_color(theme.border)
                    .child(
                        Avatar::new(account.label().to_owned())
                            .size(px(20.))
                            .color(theme.account_tag(account)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(account.email.clone()),
                    )
                    .child(
                        Button::new(("remove-account", id.0 as usize), "Remove")
                            .ghost()
                            .small()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.remove_account(id, cx);
                            })),
                    )
                    .into_any_element()
            })
            .collect();
        let stats = self.stats.as_ref().map_or_else(
            || "…".to_owned(),
            |stats| {
                format!(
                    "{} threads, {} messages cached",
                    stats.threads, stats.messages
                )
            },
        );
        let mode_button = |id: &'static str, target: ThemeMode| {
            Button::new(id, target.label())
                .selected(mode == target)
                .on_click(move |_, _, cx| set_theme_mode(target, cx))
        };
        div().track_focus(&self.focus_handle).child(
            ModalFrame::new()
                .title("Settings")
                .width(px(520.))
                .child(
                    Self::section("Appearance", cx).child(
                        div()
                            .flex()
                            .gap(space::S2)
                            .child(mode_button("theme-system", ThemeMode::System))
                            .child(mode_button("theme-light", ThemeMode::Light))
                            .child(mode_button("theme-dark", ThemeMode::Dark)),
                    ),
                )
                .child(
                    Self::section("Accounts", cx)
                        .children(accounts)
                        .child(
                            div().flex().child(
                                Button::new("settings-add-account", "Add Google account")
                                    .icon(IconName::Plus)
                                    .action(Box::new(AddAccount)),
                            ),
                        )
                        .child(Self::line("Google sign-in", google, cx))
                        .when(demo, |el| {
                            el.child(Self::line("Mode", "Demo data (nothing is sent)", cx))
                        }),
                )
                .child(
                    Self::section("AI and data", cx)
                        .child(Self::line("Assistant", ai, cx))
                        .child(Self::line("Local cache", stats, cx)),
                )
                .footer(
                    Button::new("settings-close", "Done")
                        .primary()
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                ),
        )
    }
}
