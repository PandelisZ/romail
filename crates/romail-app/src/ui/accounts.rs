//! Adding an account and signing in again (OAuth). Owner: accounts agent.
//!
//! A modal that walks through the sign-in:
//!
//! 1. **Credentials** (only when no Google OAuth client is configured): how
//!    to get a client id and secret, and two fields to paste them into. They
//!    are saved with [`prefs::update_config`]; nothing is embedded in the app.
//! 2. **Starting**: `MailService::begin_add_account` off the UI thread.
//! 3. **Waiting**: Google's consent page is open in the system browser. The
//!    modal shows how long it has been waiting and offers to open the page
//!    again (`enter`) or copy its link (`c`). Closing the modal cancels the
//!    flow.
//! 4. **Failed**: the reason, with `enter` to try again.
//! 5. **Added**: name the account (alias) and give it a colour, saved with
//!    `MailService::update_account`. Signing in again skips this step.
//!
//! Entry points: [`AddAccountFlow::new`]; [`request_reauth`] before opening
//! it makes it a "sign in again" for that account.

use crate::keymap::{Cancel, Confirm, display_keys};
use crate::state::{AppState, Mailbox, MailboxEvent};
use crate::theme::{Theme, hex_color, radius, space, text};
use crate::ui::components::toast::{self, Toast};
use crate::ui::components::{Button, Icon, IconName, KeyHint, ModalFrame};
use crate::ui::settings::prefs;
use crate::ui::text_input::{self as ti, TextField, TextInput, TextInputEvent};
use gpui::{
    App, ClipboardItem, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    FontWeight, Global, KeyDownEvent, Subscription, Window, div, prelude::*, px,
};
use romail_core::color::{ACCOUNT_COLORS, normalize_hex};
use romail_core::service::{AuthFlow, MailService};
use romail_core::{Account, AccountId, Error, ServiceEvent};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Where a Google OAuth client is created.
pub const CONSOLE_URL: &str = "https://console.cloud.google.com/apis/credentials";

/// After this long the modal says the sign-in looks stuck.
pub const SLOW_AFTER: Duration = Duration::from_secs(120);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlowState {
    /// No OAuth client configured: ask for one.
    NeedsCredentials,
    Starting,
    /// The browser is open; waiting for the redirect.
    Waiting(AuthFlow),
    Failed(String),
    /// Signed in; choosing an alias and colour.
    Added(Box<Account>),
}

struct ReauthRequest(AccountId);
impl Global for ReauthRequest {}

/// Make the next [`AddAccountFlow`] a "sign in again" for `account`.
pub fn request_reauth(account: AccountId, cx: &mut App) {
    cx.set_global(ReauthRequest(account));
}

/// A client id pasted by the user looks plausible. Only a hint: Google is
/// the judge.
pub fn looks_like_client_id(value: &str) -> bool {
    let value = value.trim();
    !value.is_empty() && !value.contains(char::is_whitespace)
}

pub struct AddAccountFlow {
    focus_handle: FocusHandle,
    service: Arc<dyn MailService>,
    state: FlowState,
    /// The account being signed in again, if this is a re-authentication.
    reauth: Option<Account>,
    client_id: Entity<TextInput>,
    client_secret: Entity<TextInput>,
    alias: Entity<TextInput>,
    color: Option<usize>,
    /// Problem with what was typed (credentials step).
    problem: Option<String>,
    waiting_since: Option<Instant>,
    /// Move the keyboard to the step's field on the next render.
    pending_focus: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DismissEvent> for AddAccountFlow {}

impl Focusable for AddAccountFlow {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self.state {
            FlowState::NeedsCredentials => self.client_id.focus_handle(cx),
            FlowState::Added(_) => self.alias.focus_handle(cx),
            _ => self.focus_handle.clone(),
        }
    }
}

impl AddAccountFlow {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        prefs::install(cx);
        let service = AppState::service(cx);
        let mailbox = AppState::mailbox(cx);
        let reauth = cx
            .has_global::<ReauthRequest>()
            .then(|| cx.remove_global::<ReauthRequest>().0)
            .and_then(|id| mailbox.read(cx).account(id).cloned());
        let config = &AppState::get(cx).config;
        let known_id = config.google.client_id.clone().unwrap_or_default();
        let client_id = cx.new(|cx| {
            TextInput::single_line(window, cx)
                .placeholder("1234-abc.apps.googleusercontent.com")
                .with_text(known_id)
        });
        let client_secret = cx.new(|cx| {
            TextInput::single_line(window, cx)
                .placeholder("GOCSPX-…")
                .masked()
        });
        let alias = cx.new(|cx| TextInput::single_line(window, cx).placeholder("Work"));
        let mut subscriptions = vec![cx.subscribe(&mailbox, Self::on_mailbox_event)];
        for input in [&client_id, &client_secret, &alias] {
            subscriptions.push(cx.subscribe_in(
                input,
                window,
                |this, _, event: &TextInputEvent, window, cx| {
                    if matches!(event, TextInputEvent::Submitted) {
                        this.confirm(window, cx);
                    }
                },
            ));
        }
        // Closing the modal (any way) abandons a sign-in that is under way.
        cx.on_release(|this, _cx| {
            if let FlowState::Waiting(flow) = &this.state {
                this.service.cancel_add_account(flow.flow_id);
            }
        })
        .detach();
        let configured = AppState::get(cx).config.google.is_configured();
        let mut this = Self {
            focus_handle: cx.focus_handle(),
            service,
            state: FlowState::NeedsCredentials,
            reauth,
            client_id,
            client_secret,
            alias,
            color: None,
            problem: None,
            waiting_since: None,
            pending_focus: false,
            _subscriptions: subscriptions,
        };
        // Demo mode has no OAuth client and needs none to explain itself.
        if configured || AppState::get(cx).config.demo {
            this.start(cx);
        }
        this
    }

    pub fn state(&self) -> &FlowState {
        &self.state
    }

    pub fn is_reauth(&self) -> bool {
        self.reauth.is_some()
    }

    pub fn problem(&self) -> Option<&str> {
        self.problem.as_deref()
    }

    /// The colour chosen in the last step (`#rrggbb`).
    pub fn chosen_color(&self) -> Option<&'static str> {
        self.color.and_then(|at| ACCOUNT_COLORS.get(at).copied())
    }

    pub fn alias_input(&self) -> &Entity<TextInput> {
        &self.alias
    }

    pub fn client_id_input(&self) -> &Entity<TextInput> {
        &self.client_id
    }

    pub fn client_secret_input(&self) -> &Entity<TextInput> {
        &self.client_secret
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        self.state = FlowState::Starting;
        self.problem = None;
        let service = self.service.clone();
        cx.spawn(async move |this, cx| {
            let flow = cx
                .background_spawn(async move { service.begin_add_account() })
                .await;
            this.update(cx, |this, cx| this.flow_started(flow, cx)).ok();
        })
        .detach();
        cx.notify();
    }

    /// What `MailService::begin_add_account` answered. Public so a host
    /// that starts the flow itself (and tests) can hand the result over.
    pub fn flow_started(&mut self, flow: romail_core::Result<AuthFlow>, cx: &mut Context<Self>) {
        match flow {
            Ok(flow) => {
                // The user asked to sign in; the consent page is Google's.
                cx.open_url(&flow.authorize_url);
                self.state = FlowState::Waiting(flow);
                self.waiting_since = Some(Instant::now());
                self.tick(cx);
            }
            Err(Error::Config(message)) if !AppState::get(cx).config.demo => {
                self.problem = Some(message);
                self.state = FlowState::NeedsCredentials;
                self.pending_focus = true;
            }
            Err(error) => self.state = FlowState::Failed(error.to_string()),
        }
        cx.notify();
    }

    /// Repaint once a second while waiting, for the elapsed time.
    fn tick(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let waiting = this.update(cx, |this, cx| {
                    cx.notify();
                    matches!(this.state, FlowState::Waiting(_))
                });
                if !matches!(waiting, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    fn save_credentials(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.client_id.read(cx).text().trim().to_owned();
        let secret = self.client_secret.read(cx).text().trim().to_owned();
        if !looks_like_client_id(&id) {
            self.problem = Some("Paste the client ID from Google Cloud first.".to_owned());
            window.focus(&self.client_id.focus_handle(cx), cx);
            cx.notify();
            return;
        }
        prefs::update_config(cx, |config| {
            config.google.client_id = Some(id);
            // "Desktop app" clients have a secret; keep an existing one if
            // the field was left empty.
            if !secret.is_empty() {
                config.google.client_secret = Some(secret);
            }
        });
        // Do not keep the secret in a text field longer than needed.
        self.client_secret.update(cx, |input, cx| input.clear(cx));
        window.focus(&self.focus_handle, cx);
        self.start(cx);
    }

    fn save_tag(&mut self, cx: &mut Context<Self>) {
        let FlowState::Added(account) = &self.state else {
            return;
        };
        let mut updated = (**account).clone();
        updated.alias = Account::normalize_alias(self.alias.read(cx).text());
        if let Some(color) = self.chosen_color() {
            updated.color = Some(color.to_owned());
        }
        if updated != **account {
            let service = self.service.clone();
            cx.background_spawn(async move {
                if let Err(error) = service.update_account(&updated) {
                    tracing::warn!(%error, "could not save the account's alias and colour");
                }
            })
            .detach();
        }
        cx.emit(DismissEvent);
    }

    fn reopen_browser(&mut self, cx: &mut Context<Self>) {
        if let FlowState::Waiting(flow) = &self.state {
            cx.open_url(&flow.authorize_url);
        }
    }

    fn copy_link(&mut self, cx: &mut Context<Self>) {
        if let FlowState::Waiting(flow) = &self.state {
            cx.write_to_clipboard(ClipboardItem::new_string(flow.authorize_url.clone()));
            toast::show(Toast::new("Sign-in link copied"), cx);
        }
    }

    /// `enter`: the step's main action.
    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match &self.state {
            FlowState::NeedsCredentials => self.save_credentials(window, cx),
            FlowState::Starting => {}
            FlowState::Waiting(_) => self.reopen_browser(cx),
            FlowState::Failed(_) => self.start(cx),
            FlowState::Added(_) => self.save_tag(cx),
        }
    }

    fn step_color(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = ACCOUNT_COLORS.len() as isize;
        let at = self.color.map_or(0, |at| at as isize + delta);
        self.color = Some(at.rem_euclid(count) as usize);
        cx.notify();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let modifiers = event.keystroke.modifiers;
        let on_root = self.focus_handle.is_focused(window);
        match (&self.state, key) {
            // Colours: `ctrl-n` / `ctrl-p` from the alias field, plain
            // arrows once `tab` has moved to the colour row.
            (FlowState::Added(_), "n") if modifiers.control => self.step_color(1, cx),
            (FlowState::Added(_), "p") if modifiers.control => self.step_color(-1, cx),
            (FlowState::Added(_), "right") if on_root => self.step_color(1, cx),
            (FlowState::Added(_), "left") if on_root => self.step_color(-1, cx),
            (FlowState::Added(_), "tab") if on_root => {
                window.focus(&self.alias.focus_handle(cx), cx)
            }
            (FlowState::Waiting(_), "c") if on_root && !modifiers.modified() => self.copy_link(cx),
            (FlowState::NeedsCredentials, "o") if modifiers.platform => cx.open_url(CONSOLE_URL),
            _ => return,
        }
        cx.stop_propagation();
    }

    fn on_mailbox_event(
        &mut self,
        _mailbox: Entity<Mailbox>,
        event: &MailboxEvent,
        cx: &mut Context<Self>,
    ) {
        let FlowState::Waiting(flow) = &self.state else {
            return;
        };
        match event {
            MailboxEvent::Service(ServiceEvent::AccountAdded { flow_id, account })
                if *flow_id == flow.flow_id =>
            {
                if self.reauth.is_some() {
                    toast::show(
                        Toast::success(format!("Signed in to {} again", account.email)),
                        cx,
                    );
                    // Finished, not abandoned: nothing to cancel on release.
                    self.state = FlowState::Starting;
                    cx.emit(DismissEvent);
                    return;
                }
                toast::show(Toast::success(format!("Added {}", account.email)), cx);
                let current = normalize_hex(&account.tag_color());
                self.color = ACCOUNT_COLORS
                    .iter()
                    .position(|c| normalize_hex(c) == current);
                let alias = account.alias.clone().unwrap_or_default();
                self.alias.update(cx, |input, cx| input.set_text(alias, cx));
                self.state = FlowState::Added(Box::new(account.clone()));
                self.pending_focus = true;
                cx.notify();
            }
            MailboxEvent::Service(ServiceEvent::AuthFailed { flow_id, message })
                if *flow_id == flow.flow_id =>
            {
                self.state = FlowState::Failed(message.clone());
                cx.notify();
            }
            _ => {}
        }
    }

    fn title(&self) -> String {
        match (&self.reauth, &self.state) {
            (_, FlowState::Added(_)) => "Name this account".to_owned(),
            (Some(account), _) => format!("Sign in to {} again", account.email),
            (None, FlowState::NeedsCredentials) => "Connect Romail to Google".to_owned(),
            (None, _) => "Add Google account".to_owned(),
        }
    }
}

/// The numbered "how to get credentials" steps, shared with onboarding.
pub fn credential_steps(cx: &App) -> impl IntoElement {
    let theme = Theme::get(cx);
    let steps = [
        "Open Google Cloud Console and create (or pick) a project.",
        "Enable the Gmail API for it.",
        "Set up the OAuth consent screen and add yourself as a test user.",
        "Create credentials: OAuth client ID, application type \"Desktop app\".",
        "Paste the client ID and client secret below.",
    ];
    div()
        .flex()
        .flex_col()
        .gap(space::S1)
        .text_size(text::SM)
        .text_color(theme.text_muted)
        .children(steps.iter().enumerate().map(|(index, step)| {
            div()
                .flex()
                .gap(space::S2)
                .child(
                    div()
                        .flex_none()
                        .w(px(14.))
                        .text_color(theme.text_faint)
                        .child(format!("{}.", index + 1)),
                )
                .child(div().flex_1().min_w_0().child(*step))
        }))
}

fn elapsed_text(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    format!("{}:{:02}", secs / 60, secs % 60)
}

impl Render for AddAccountFlow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        // Each step keeps the keyboard somewhere useful.
        if std::mem::take(&mut self.pending_focus) {
            match &self.state {
                FlowState::Added(_) => window.focus(&self.alias.focus_handle(cx), cx),
                FlowState::NeedsCredentials => window.focus(&self.client_id.focus_handle(cx), cx),
                _ => {}
            }
        }
        let body =
            match &self.state {
                FlowState::NeedsCredentials => div()
                    .flex()
                    .flex_col()
                    .gap(space::S3)
                    .child(div().text_color(theme.text_muted).child(
                        "Romail signs in with a Google OAuth client that belongs to you. \
                         It takes a few minutes to create one, once.",
                    ))
                    .child(credential_steps(cx))
                    .child(TextField::new(&self.client_id).label("Client ID"))
                    .child(TextField::new(&self.client_secret).label("Client secret"))
                    .child(
                        div()
                            .text_size(text::XS)
                            .text_color(theme.text_faint)
                            .child(
                                "Saved in ~/Library/Application Support/Romail/config.toml, \
                             readable only by you. ROMAIL_GOOGLE_CLIENT_ID and \
                             ROMAIL_GOOGLE_CLIENT_SECRET work too.",
                            ),
                    )
                    .when_some(self.problem.clone(), |el, problem| {
                        el.child(div().text_color(theme.danger).child(problem))
                    }),
                FlowState::Starting => div()
                    .text_color(theme.text_muted)
                    .child("Starting sign-in…"),
                FlowState::Waiting(_) => {
                    let elapsed = self
                        .waiting_since
                        .map(|at| at.elapsed())
                        .unwrap_or_default();
                    div()
                        .flex()
                        .flex_col()
                        .gap(space::S2)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(space::S2)
                                .child(
                                    Icon::new(IconName::Refresh)
                                        .size(px(14.))
                                        .color(theme.accent),
                                )
                                .child("Finish signing in with Google in your browser.")
                                .child(div().flex_1())
                                .child(
                                    div()
                                        .text_size(text::SM)
                                        .text_color(theme.text_faint)
                                        .child(elapsed_text(elapsed)),
                                ),
                        )
                        .child(
                            div()
                                .text_size(text::SM)
                                .text_color(theme.text_muted)
                                .child(
                                    "Romail asks for access to read, send and organise your mail. \
                         This window updates when you are done.",
                                ),
                        )
                        .when(elapsed >= SLOW_AFTER, |el| {
                            el.child(div().text_size(text::SM).text_color(theme.warning).child(
                                "Still waiting. If the browser tab is gone, open the page again \
                             or copy the link.",
                            ))
                        })
                }
                FlowState::Failed(message) => div()
                    .flex()
                    .flex_col()
                    .gap(space::S2)
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.danger)
                            .child("Sign-in did not finish"),
                    )
                    .child(div().text_color(theme.text_muted).child(message.clone())),
                FlowState::Added(account) => div()
                    .flex()
                    .flex_col()
                    .gap(space::S3)
                    .child(div().text_color(theme.text_muted).child(format!(
                        "{} is syncing. Give it a short name and a colour so its mail is easy \
                     to tell apart.",
                        account.email
                    )))
                    .child(TextField::new(&self.alias).label("Alias"))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .child(
                                div()
                                    .w(px(52.))
                                    .text_size(text::SM)
                                    .text_color(theme.text_muted)
                                    .child("Colour"),
                            )
                            .children(ACCOUNT_COLORS.iter().enumerate().map(|(index, color)| {
                                let active = self.color == Some(index);
                                div()
                                    .id(("account-color", index))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .size(px(20.))
                                    .rounded(radius::FULL)
                                    .border_2()
                                    .border_color(if active {
                                        theme.text
                                    } else {
                                        gpui::transparent_black()
                                    })
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.color = Some(index);
                                        cx.notify();
                                    }))
                                    .children(hex_color(color).map(|fill| {
                                        div().size(px(14.)).rounded(radius::FULL).bg(fill)
                                    }))
                            }))
                            .child(div().flex_1())
                            .child(KeyHint::new(display_keys("ctrl-p")).subtle())
                            .child(KeyHint::new(display_keys("ctrl-n")).subtle()),
                    ),
            };
        let close = |label: &'static str, cx: &mut Context<Self>| {
            Button::new("add-account-close", label)
                .key(display_keys("escape"))
                .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent)))
        };
        let primary = |label: &'static str, cx: &mut Context<Self>| {
            Button::new("add-account-primary", label)
                .primary()
                .key(display_keys("enter"))
                .on_click(cx.listener(|this, _, window, cx| this.confirm(window, cx)))
        };
        let footer = div().flex().flex_1().items_center().gap(space::S2);
        let footer = match &self.state {
            FlowState::NeedsCredentials => footer
                .child(
                    Button::new("add-account-console", "Open Google Cloud Console")
                        .key(display_keys("cmd-o"))
                        .on_click(cx.listener(|_, _, _, cx| cx.open_url(CONSOLE_URL))),
                )
                .child(div().flex_1())
                .child(close("Cancel", cx))
                .child(primary("Save and sign in", cx)),
            FlowState::Starting => footer.child(div().flex_1()).child(close("Cancel", cx)),
            FlowState::Waiting(_) => footer
                .child(
                    Button::new("add-account-copy", "Copy link")
                        .key("C")
                        .on_click(cx.listener(|this, _, _, cx| this.copy_link(cx))),
                )
                .child(div().flex_1())
                .child(close("Cancel", cx))
                .child(primary("Open the page again", cx)),
            FlowState::Failed(_) => footer
                .child(div().flex_1())
                .child(close("Close", cx))
                .child(primary("Try again", cx)),
            FlowState::Added(_) => footer
                .child(div().flex_1())
                .child(close("Skip", cx))
                .child(primary("Done", cx)),
        };
        div()
            .id("add-account")
            .key_context("AddAccount Modal")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &Confirm, window, cx| this.confirm(window, cx)))
            .on_action(cx.listener(|_, _: &Cancel, _, cx| cx.emit(DismissEvent)))
            // `tab` from the alias goes to the colour row and back.
            .capture_action(cx.listener(|this, _: &ti::FocusNextField, window, cx| {
                if matches!(this.state, FlowState::Added(_)) {
                    window.focus(&this.focus_handle, cx);
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .on_key_down(cx.listener(Self::on_key_down))
            .child(
                ModalFrame::new()
                    .title(self.title())
                    .width(px(520.))
                    .child(
                        div()
                            .text_size(text::BASE)
                            .text_color(theme.text)
                            .child(body),
                    )
                    .footer(footer),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_ids_are_one_token() {
        assert!(looks_like_client_id(" 123-abc.apps.googleusercontent.com "));
        assert!(!looks_like_client_id(""));
        assert!(!looks_like_client_id("two words"));
    }

    #[test]
    fn elapsed_time_is_minutes_and_seconds() {
        assert_eq!(elapsed_text(Duration::from_secs(5)), "0:05");
        assert_eq!(elapsed_text(Duration::from_secs(125)), "2:05");
    }
}
