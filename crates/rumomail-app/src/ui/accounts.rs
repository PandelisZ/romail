//! Adding an account, and changing how an existing one connects.
//! Owner: settings & chrome.
//!
//! The default way in is **an e-mail address and an app password** (IMAP +
//! SMTP, `MailService::connect_account`). Nothing else is needed: no Google
//! Cloud project, no OAuth client. The modal walks through it:
//!
//! 1. **Form**: address and app password, with the three things Google asks
//!    of the user spelled out (2-Step Verification on, create an app
//!    password, paste its 16 letters; spaces do not matter). The servers are
//!    filled in from the address (`ServerSettings::for_email`) and can be
//!    changed under **Advanced** (`cmd-shift-a`), which is also where the
//!    old path lives: **"Sign in with Google (OAuth client required)"**
//!    (`cmd-g`).
//! 2. **Connecting**: the live test, stage by stage
//!    (`ServiceEvent::ConnectionTestProgress`). `escape` cancels it.
//! 3. A failure returns to the form with the stage that failed, a precise
//!    sentence (`ConnectionErrorKind::message`), what the server said, and
//!    what to do about it, with links that open only when asked (`cmd-o`).
//! 4. **Added**: name the account (alias) and give it a colour. A colour
//!    another account already uses is pointed out and an unused one is
//!    suggested.
//!
//! The same modal changes an IMAP account's password or servers
//! ([`request_reauth`] / [`request_edit_connection`], through
//! `MailService::update_connection`), signs a Gmail API account in again
//! ([`request_reauth`]), re-authorises one that lacks the settings scope
//! ([`request_reauthorize`]), and opens straight on the OAuth path
//! ([`request_oauth`]).
//!
//! The app password lives in a masked field, goes to the service inside an
//! `AppPassword` (redacted in `Debug`, zeroed on drop) and is never logged,
//! shown, copied or put into an error message here.
//!
//! Entry point: [`AddAccountFlow::new`].

use crate::brand::Illustration;
use crate::keymap::{Cancel, Confirm, display_keys};
use crate::state::{AppState, Mailbox, MailboxEvent};
use crate::theme::{Theme, hex_color, radius, space, text};
use crate::ui::a11y::{self, Accessible as _};
use crate::ui::components::toast::{self, Toast};
use crate::ui::components::{Button, Icon, IconName, KeyHint, ModalFrame};
use crate::ui::settings::prefs;
use crate::ui::text_input::{self as ti, TextField, TextInput, TextInputEvent};
use gpui::{
    App, ClipboardItem, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    FontWeight, Global, KeyDownEvent, Role, Subscription, Window, div, img, prelude::*, px,
};
use rumomail_core::account::{
    AppPassword, AuthMethod, Connection, ConnectionErrorKind, ConnectionFailure, ConnectionRequest,
    ConnectionStage, GOOGLE_TWO_STEP_URL, MailProvider, ServerEndpoint, ServerSettings,
    TransportSecurity,
};
use rumomail_core::cancel::CancelToken;
use rumomail_core::color::{ACCOUNT_COLORS, normalize_hex};
use rumomail_core::service::{AuthFlow, ConnectionOutcome, MailService};
use rumomail_core::{Account, AccountId, Address, Error, ServiceEvent};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Where a Google OAuth client is created (Advanced path only).
pub const CONSOLE_URL: &str = "https://console.cloud.google.com/apis/credentials";

/// After this long the OAuth step says the sign-in looks stuck.
pub const SLOW_AFTER: Duration = Duration::from_secs(120);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlowState {
    /// E-mail and app password (and, opened, Advanced). The default.
    Form,
    /// The live connection test is running.
    Connecting,
    /// OAuth path, no client configured: ask for one.
    NeedsCredentials,
    /// OAuth path: asking the service for the consent page.
    Starting,
    /// OAuth path: the browser is open; waiting for the redirect.
    Waiting(AuthFlow),
    /// OAuth path: the sign-in did not finish.
    Failed(String),
    /// Connected; choosing an alias and colour.
    Added(Box<Account>),
}

/// What the modal is for.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Purpose {
    /// A new account.
    Add,
    /// Change an IMAP account's password or servers.
    Update(Box<Account>),
    /// Sign a Gmail API account in again.
    Reauth(Box<Account>),
    /// OAuth again for the scopes this build needs (filters, vacation).
    Reauthorize(Box<Account>),
}

#[derive(Clone, Copy)]
enum Request {
    Reauth(AccountId),
    Reauthorize(AccountId),
    Oauth,
}

struct PendingRequest(Request);
impl Global for PendingRequest {}

/// Make the next [`AddAccountFlow`] a "sign in again" for `account`: the
/// app-password form for an IMAP account, Google's consent page for a Gmail
/// API account.
pub fn request_reauth(account: AccountId, cx: &mut App) {
    cx.set_global(PendingRequest(Request::Reauth(account)));
}

/// Make the next [`AddAccountFlow`] change the app password or servers of
/// an IMAP account (the same form as [`request_reauth`] shows for one).
pub fn request_edit_connection(account: AccountId, cx: &mut App) {
    request_reauth(account, cx);
}

/// Make the next [`AddAccountFlow`] re-authorise a Gmail API account that
/// was signed in before RumoMail asked for the settings scope
/// (`MailService::begin_reauthorize`).
pub fn request_reauthorize(account: AccountId, cx: &mut App) {
    cx.set_global(PendingRequest(Request::Reauthorize(account)));
}

/// Make the next [`AddAccountFlow`] open on "Sign in with Google".
pub fn request_oauth(cx: &mut App) {
    cx.set_global(PendingRequest(Request::Oauth));
}

/// A client id pasted by the user looks plausible. Only a hint: Google is
/// the judge.
pub fn looks_like_client_id(value: &str) -> bool {
    let value = value.trim();
    !value.is_empty() && !value.contains(char::is_whitespace)
}

/// The transport a port implies. RumoMail never connects without encryption,
/// so the only question is whether TLS starts at once (993, 465) or after
/// `STARTTLS` (everything else).
pub fn security_for_port(port: u16) -> TransportSecurity {
    match port {
        993 | 465 => TransportSecurity::Tls,
        _ => TransportSecurity::StartTls,
    }
}

/// The first of the offered colours no other account uses; `None` when all
/// are taken.
pub fn unused_color(others: &[Account]) -> Option<usize> {
    let taken: Vec<Option<String>> = others
        .iter()
        .map(|account| normalize_hex(&account.tag_color()))
        .collect();
    ACCOUNT_COLORS
        .iter()
        .position(|color| !taken.contains(&normalize_hex(color)))
}

/// The account (other than `this`) that already uses `color`.
pub fn color_clash<'a>(
    color: &str,
    this: Option<AccountId>,
    accounts: &'a [Account],
) -> Option<&'a Account> {
    let wanted = normalize_hex(color)?;
    accounts
        .iter()
        .filter(|account| Some(account.id) != this)
        .find(|account| normalize_hex(&account.tag_color()).as_ref() == Some(&wanted))
}

static NEXT_TEST_ID: AtomicU64 = AtomicU64::new(1);

struct RunningTest {
    id: u64,
    cancel: CancelToken,
}

/// The editable server settings under Advanced.
struct ServerFields {
    imap_host: Entity<TextInput>,
    imap_port: Entity<TextInput>,
    smtp_host: Entity<TextInput>,
    smtp_port: Entity<TextInput>,
    username: Entity<TextInput>,
}

impl ServerFields {
    fn all(&self) -> [&Entity<TextInput>; 5] {
        [
            &self.imap_host,
            &self.imap_port,
            &self.smtp_host,
            &self.smtp_port,
            &self.username,
        ]
    }
}

pub struct AddAccountFlow {
    focus_handle: FocusHandle,
    service: Arc<dyn MailService>,
    mailbox: Entity<Mailbox>,
    state: FlowState,
    purpose: Purpose,
    // ---- the form ----
    email: Entity<TextInput>,
    password: Entity<TextInput>,
    servers: ServerFields,
    advanced: bool,
    /// The user changed a server field: the address no longer refills them.
    servers_edited: bool,
    /// What the address filled the server fields with.
    autofill: Option<(MailProvider, [String; 5])>,
    auth: AuthMethod,
    /// The provider the servers were filled in for.
    provider: MailProvider,
    /// What was wrong with the input (nothing was tried).
    problem: Option<String>,
    /// How the last live test ended, when it failed.
    failure: Option<ConnectionFailure>,
    /// Stages the running (or last) test has passed.
    passed: Vec<ConnectionStage>,
    test: Option<RunningTest>,
    // ---- OAuth path ----
    client_id: Entity<TextInput>,
    client_secret: Entity<TextInput>,
    waiting_since: Option<Instant>,
    // ---- naming ----
    alias: Entity<TextInput>,
    color: Option<usize>,
    /// The account's own colour was taken and another one was preselected.
    color_suggested: bool,
    /// Move the keyboard to the step's field on the next render.
    pending_focus: bool,
    /// The sheet's body: it scrolls when the window is too short for it.
    body_scroll: gpui::ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DismissEvent> for AddAccountFlow {}

impl Focusable for AddAccountFlow {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self.state {
            FlowState::Form if matches!(self.purpose, Purpose::Update(_)) => {
                self.password.focus_handle(cx)
            }
            FlowState::Form => self.email.focus_handle(cx),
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
        let request = cx
            .has_global::<PendingRequest>()
            .then(|| cx.remove_global::<PendingRequest>().0);
        let account_of = |id: AccountId, cx: &App| mailbox.read(cx).account(id).cloned();
        let (purpose, oauth) = match request {
            Some(Request::Reauth(id)) => match account_of(id, cx) {
                Some(account) if matches!(account.connection, Connection::ImapSmtp { .. }) => {
                    (Purpose::Update(Box::new(account)), false)
                }
                Some(account) => (Purpose::Reauth(Box::new(account)), true),
                None => (Purpose::Add, false),
            },
            Some(Request::Reauthorize(id)) => match account_of(id, cx) {
                Some(account) => (Purpose::Reauthorize(Box::new(account)), true),
                None => (Purpose::Add, false),
            },
            Some(Request::Oauth) => (Purpose::Add, true),
            None => (Purpose::Add, false),
        };
        let config = &AppState::get(cx).config;
        let known_id = config.google.client_id.clone().unwrap_or_default();
        let oauth_ready = config.google.is_configured() || config.demo;

        let line = |placeholder: &'static str, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| TextInput::single_line(window, cx).placeholder(placeholder))
        };
        let email = line("you@gmail.com", window, cx);
        let password = cx.new(|cx| {
            TextInput::single_line(window, cx)
                .placeholder("abcd efgh ijkl mnop")
                .masked()
        });
        let servers = ServerFields {
            imap_host: line("imap.gmail.com", window, cx),
            imap_port: line("993", window, cx),
            smtp_host: line("smtp.gmail.com", window, cx),
            smtp_port: line("465", window, cx),
            username: line("Same as the address", window, cx),
        };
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
        let alias = line("Work", window, cx);

        let mut subscriptions = vec![cx.subscribe(&mailbox, Self::on_mailbox_event)];
        for input in [&email, &password, &client_id, &client_secret, &alias]
            .into_iter()
            .chain(servers.all())
        {
            subscriptions.push(cx.subscribe_in(input, window, Self::on_input_event));
        }
        // Closing the modal (any way) abandons whatever is under way.
        cx.on_release(|this, _cx| {
            if let FlowState::Waiting(flow) = &this.state {
                this.service.cancel_add_account(flow.flow_id);
            }
            if let Some(test) = &this.test {
                test.cancel.cancel();
            }
        })
        .detach();

        let mut this = Self {
            focus_handle: cx.focus_handle(),
            service,
            mailbox,
            state: FlowState::Form,
            purpose,
            email,
            password,
            servers,
            advanced: false,
            servers_edited: false,
            autofill: None,
            auth: AuthMethod::Password,
            provider: MailProvider::Gmail,
            problem: None,
            failure: None,
            passed: Vec::new(),
            test: None,
            client_id,
            client_secret,
            waiting_since: None,
            alias,
            color: None,
            color_suggested: false,
            pending_focus: false,
            body_scroll: gpui::ScrollHandle::new(),
            _subscriptions: subscriptions,
        };
        if let Purpose::Update(account) = &this.purpose {
            // The address is fixed; the stored servers are the starting point.
            let account = (**account).clone();
            this.email.update(cx, |input, cx| {
                input.set_text(account.email.clone(), cx);
                input.set_disabled(true, cx);
            });
            if let Some(settings) = account.connection.settings() {
                this.fill_servers(settings, cx);
                this.auth = settings.auth;
            }
        }
        if oauth {
            if oauth_ready {
                this.start_oauth(cx);
            } else {
                this.state = FlowState::NeedsCredentials;
            }
        }
        this
    }

    // ---- reading (tests and hosts) ----

    pub fn state(&self) -> &FlowState {
        &self.state
    }

    /// Signing an existing account in again (either connection kind).
    pub fn is_reauth(&self) -> bool {
        !matches!(self.purpose, Purpose::Add)
    }

    pub fn problem(&self) -> Option<&str> {
        self.problem.as_deref()
    }

    /// How the last live test failed.
    pub fn failure(&self) -> Option<&ConnectionFailure> {
        self.failure.as_ref()
    }

    /// Stages the running (or last) test passed, in order.
    pub fn passed_stages(&self) -> &[ConnectionStage] {
        &self.passed
    }

    pub fn advanced_open(&self) -> bool {
        self.advanced
    }

    /// The provider the address was recognised as.
    pub fn provider(&self) -> MailProvider {
        self.provider
    }

    /// The colour chosen in the last step (`#rrggbb`).
    pub fn chosen_color(&self) -> Option<&'static str> {
        self.color.and_then(|at| ACCOUNT_COLORS.get(at).copied())
    }

    /// An unused colour was preselected because the account's own was taken.
    pub fn color_was_suggested(&self) -> bool {
        self.color_suggested
    }

    pub fn email_input(&self) -> &Entity<TextInput> {
        &self.email
    }
    pub fn password_input(&self) -> &Entity<TextInput> {
        &self.password
    }
    pub fn imap_host_input(&self) -> &Entity<TextInput> {
        &self.servers.imap_host
    }
    pub fn smtp_host_input(&self) -> &Entity<TextInput> {
        &self.servers.smtp_host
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

    /// A Google address whose typed password cannot be an app password
    /// (16 letters): said before anything is tried.
    pub fn password_warning(&self, cx: &App) -> Option<&'static str> {
        let typed = self.password.read(cx).text();
        if typed.trim().is_empty() || self.provider != MailProvider::Gmail {
            return None;
        }
        let looks_right = AppPassword::from_user_input(typed, self.provider)
            .is_ok_and(|password| password.looks_like_google_app_password());
        (!looks_right).then_some(
            "This does not look like an app password (16 letters). Your normal Google \
             password will not work here.",
        )
    }

    // ---- the form ----

    /// Keep the password field's placeholder in the provider's words.
    fn sync_password_copy(&mut self, cx: &mut Context<Self>) {
        let placeholder = password_placeholder(self.provider);
        self.password.update(cx, |input, cx| {
            if input.placeholder_text() != placeholder {
                input.set_placeholder(placeholder, cx);
            }
        });
    }

    fn fill_servers(&mut self, settings: &ServerSettings, cx: &mut Context<Self>) {
        self.provider = settings.provider;
        self.sync_password_copy(cx);
        let values = [
            settings.imap.host.clone(),
            settings.imap.port.to_string(),
            settings.smtp.host.clone(),
            settings.smtp.port.to_string(),
            settings.username.clone(),
        ];
        for (input, value) in self.servers.all().into_iter().zip(values.iter()) {
            input.update(cx, |input, cx| input.set_text(value.clone(), cx));
        }
        self.autofill = Some((settings.provider, values));
    }

    fn server_values(&self, cx: &App) -> [String; 5] {
        self.servers
            .all()
            .map(|input| input.read(cx).text().trim().to_owned())
    }

    /// A server field changed. Text fields report changes after the fact,
    /// so "did the user type this?" is answered by comparing with what was
    /// filled in for the address.
    fn servers_changed(&mut self, cx: &mut Context<Self>) {
        let current = self.server_values(cx);
        match &self.autofill {
            Some((provider, filled)) => {
                self.servers_edited = current != *filled;
                // Another server is another provider; a different port or
                // login name is not.
                self.provider = if current[0] == filled[0] {
                    *provider
                } else {
                    MailProvider::Other
                };
            }
            None => {
                self.servers_edited = true;
                self.provider = MailProvider::Other;
            }
        }
        self.sync_password_copy(cx);
    }

    fn email_changed(&mut self, cx: &mut Context<Self>) {
        if self.servers_edited || matches!(self.purpose, Purpose::Update(_)) {
            return;
        }
        let email = self.email.read(cx).text().to_owned();
        if let Some(settings) = ServerSettings::for_email(&email) {
            self.fill_servers(&settings, cx);
        }
    }

    fn on_input_event(
        &mut self,
        input: &Entity<TextInput>,
        event: &TextInputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TextInputEvent::Submitted => self.confirm(window, cx),
            TextInputEvent::Changed => {
                if *input == self.email {
                    self.email_changed(cx);
                } else if self.servers.all().contains(&input) {
                    self.servers_changed(cx);
                }
                if self.problem.take().is_some() || *input == self.password {
                    cx.notify();
                }
            }
            _ => {}
        }
    }

    pub fn set_advanced(&mut self, open: bool, cx: &mut Context<Self>) {
        self.advanced = open;
        cx.notify();
    }

    /// The scroll position of the sheet's body (tests and hosts).
    pub fn body_scroll(&self) -> &gpui::ScrollHandle {
        &self.body_scroll
    }

    /// What the form asks the service to try. `Err` is a sentence about the
    /// input; nothing was sent anywhere.
    fn build_request(&self, cx: &App) -> Result<ConnectionRequest, String> {
        let email = self.email.read(cx).text().trim().to_owned();
        let address = Address::parse(&email).ok_or("Enter your e-mail address.")?;
        let mut settings =
            ServerSettings::for_email(&address.email).ok_or("Enter your e-mail address.")?;
        if let Purpose::Update(account) = &self.purpose
            && let Some(stored) = account.connection.settings()
        {
            settings = stored.clone();
        }
        if self.servers_edited {
            let field = |input: &Entity<TextInput>| input.read(cx).text().trim().to_owned();
            let port = |input: &Entity<TextInput>, what: &str| {
                field(input)
                    .parse::<u16>()
                    .ok()
                    .filter(|port| *port != 0)
                    .ok_or(format!("Enter the {what} port as a number."))
            };
            let imap_port = port(&self.servers.imap_port, "IMAP")?;
            let smtp_port = port(&self.servers.smtp_port, "SMTP")?;
            let username = field(&self.servers.username);
            settings = ServerSettings {
                provider: self.provider,
                imap: ServerEndpoint {
                    host: field(&self.servers.imap_host),
                    port: imap_port,
                    security: security_for_port(imap_port),
                },
                smtp: ServerEndpoint {
                    host: field(&self.servers.smtp_host),
                    port: smtp_port,
                    security: security_for_port(smtp_port),
                },
                username: if username.is_empty() {
                    address.email.to_ascii_lowercase()
                } else {
                    username
                },
                auth: self.auth,
            };
        }
        settings.auth = self.auth;
        let password = match self.auth {
            AuthMethod::Password => Some(
                AppPassword::from_user_input(self.password.read(cx).text(), settings.provider)
                    .map_err(|error| error.to_string())?,
            ),
            AuthMethod::XOAuth2 => None,
        };
        let request = ConnectionRequest {
            email: address.email.to_ascii_lowercase(),
            display_name: address.name.clone().unwrap_or_default(),
            settings,
            password,
        };
        request.validate().map_err(|error| error.to_string())?;
        Ok(request)
    }

    /// Run the live test and, if it passes, add (or update) the account.
    fn connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let request = match self.build_request(cx) {
            Ok(request) => request,
            Err(problem) => {
                let field = if problem.contains("password") {
                    &self.password
                } else if problem.contains("port") || problem.contains("server") {
                    self.advanced = true;
                    &self.servers.imap_host
                } else {
                    &self.email
                };
                window.focus(&field.focus_handle(cx), cx);
                self.problem = Some(problem);
                self.body_scroll.scroll_to_bottom();
                cx.notify();
                return;
            }
        };
        self.problem = None;
        self.failure = None;
        self.passed.clear();
        let test_id = NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed);
        let cancel = CancelToken::new();
        self.test = Some(RunningTest {
            id: test_id,
            cancel: cancel.clone(),
        });
        self.state = FlowState::Connecting;
        window.focus(&self.focus_handle, cx);
        let service = self.service.clone();
        let update = match &self.purpose {
            Purpose::Update(account) => Some(account.id),
            _ => None,
        };
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_spawn(async move {
                    match update {
                        Some(account) => {
                            service.update_connection(account, test_id, &request, &cancel)
                        }
                        None => service.connect_account(test_id, &request, &cancel),
                    }
                })
                .await;
            this.update(cx, |this, cx| {
                this.connection_finished(test_id, outcome, cx)
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// The id of the live test that is running.
    pub fn running_test(&self) -> Option<u64> {
        self.test.as_ref().map(|test| test.id)
    }

    /// What `connect_account` / `update_connection` answered for the test
    /// `test_id`. Public so a host that runs the call itself (and tests) can
    /// hand the result over. Answers for a test that is no longer the
    /// running one (cancelled, superseded) are ignored.
    pub fn connection_finished(
        &mut self,
        test_id: u64,
        outcome: rumomail_core::Result<ConnectionOutcome>,
        cx: &mut Context<Self>,
    ) {
        if self.running_test() != Some(test_id) {
            return;
        }
        self.test = None;
        self.pending_focus = true;
        match outcome {
            Ok(ConnectionOutcome {
                account: Some(account),
                report,
            }) => {
                self.passed = report.passed;
                // The secret has done its job.
                self.password.update(cx, |input, cx| input.clear(cx));
                if matches!(self.purpose, Purpose::Update(_)) {
                    toast::show(
                        Toast::success(format!("{} is connected again", account.email)),
                        cx,
                    );
                    self.state = FlowState::Form;
                    cx.emit(DismissEvent);
                    return;
                }
                toast::show(Toast::success(format!("Added {}", account.email)), cx);
                self.begin_naming(account, cx);
            }
            Ok(ConnectionOutcome { report, .. }) => {
                self.passed = report.passed;
                self.failure = Some(report.failure.unwrap_or_else(|| {
                    ConnectionFailure::new(
                        ConnectionStage::ImapConnect,
                        ConnectionErrorKind::Other,
                        "",
                    )
                }));
                self.state = FlowState::Form;
                // What went wrong is the last thing in the form: on screen,
                // whatever the window's height.
                self.body_scroll.scroll_to_bottom();
            }
            Err(Error::Cancelled) => self.state = FlowState::Form,
            Err(error) => {
                self.problem = Some(error.to_string());
                self.state = FlowState::Form;
                self.body_scroll.scroll_to_bottom();
            }
        }
        cx.notify();
    }

    fn cancel_test(&mut self, cx: &mut Context<Self>) {
        if let Some(test) = self.test.take() {
            test.cancel.cancel();
        }
        self.passed.clear();
        self.state = FlowState::Form;
        self.pending_focus = true;
        cx.notify();
    }

    /// The link `cmd-o` opens: what the failure's guidance points at, else
    /// the provider's app-password page.
    fn help_url(&self) -> Option<&'static str> {
        self.failure
            .as_ref()
            .and_then(|failure| {
                failure
                    .kind
                    .guidance(self.provider)
                    .iter()
                    .find_map(|guidance| guidance.url)
            })
            .or_else(|| self.provider.app_password_url())
    }

    // ---- OAuth path (Advanced) ----

    fn begin_oauth(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let config = &AppState::get(cx).config;
        if config.google.is_configured() || config.demo {
            window.focus(&self.focus_handle, cx);
            self.start_oauth(cx);
        } else {
            self.state = FlowState::NeedsCredentials;
            self.problem = None;
            self.pending_focus = true;
            cx.notify();
        }
    }

    fn start_oauth(&mut self, cx: &mut Context<Self>) {
        self.state = FlowState::Starting;
        self.pending_focus = true;
        self.problem = None;
        let service = self.service.clone();
        let reauthorize = match &self.purpose {
            Purpose::Reauthorize(account) => Some(account.id),
            _ => None,
        };
        cx.spawn(async move |this, cx| {
            let flow = cx
                .background_spawn(async move {
                    match reauthorize {
                        Some(account) => service.begin_reauthorize(account),
                        None => service.begin_add_account(),
                    }
                })
                .await;
            this.update(cx, |this, cx| this.flow_started(flow, cx)).ok();
        })
        .detach();
        cx.notify();
    }

    /// What `MailService::begin_add_account` answered. Public so a host
    /// that starts the flow itself (and tests) can hand the result over.
    pub fn flow_started(&mut self, flow: rumomail_core::Result<AuthFlow>, cx: &mut Context<Self>) {
        // The form's fields are gone on this path: the keyboard goes to the
        // modal itself (`enter`, `c`), or to the client id field.
        self.pending_focus = true;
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
        self.start_oauth(cx);
    }

    fn reopen_browser(&mut self, cx: &mut Context<Self>) {
        if let FlowState::Waiting(flow) = &self.state {
            cx.open_url(&flow.authorize_url);
        }
    }

    fn copy_link(&mut self, cx: &mut Context<Self>) {
        if let FlowState::Waiting(flow) = &self.state {
            cx.write_to_clipboard(ClipboardItem::new_string(flow.authorize_url.clone()));
            toast::show(Toast::copied("Sign-in link copied"), cx);
        }
    }

    /// Back from the OAuth path to the form (only when adding an account).
    fn back_to_form(&mut self, cx: &mut Context<Self>) -> bool {
        if !matches!(self.purpose, Purpose::Add) {
            return false;
        }
        match &self.state {
            FlowState::Waiting(flow) => self.service.cancel_add_account(flow.flow_id),
            FlowState::NeedsCredentials | FlowState::Starting | FlowState::Failed(_) => {}
            _ => return false,
        }
        self.state = FlowState::Form;
        self.problem = None;
        self.pending_focus = true;
        cx.notify();
        true
    }

    // ---- naming ----

    fn begin_naming(&mut self, account: Account, cx: &mut Context<Self>) {
        let others: Vec<Account> = self
            .mailbox
            .read(cx)
            .accounts()
            .iter()
            .filter(|other| other.id != account.id)
            .cloned()
            .collect();
        let own = account.tag_color();
        let own_index = ACCOUNT_COLORS
            .iter()
            .position(|c| normalize_hex(c) == normalize_hex(&own));
        self.color_suggested = false;
        self.color = own_index;
        if color_clash(&own, Some(account.id), &others).is_some()
            && let Some(free) = unused_color(&others)
        {
            self.color = Some(free);
            self.color_suggested = true;
        }
        let alias = account.alias.clone().unwrap_or_default();
        self.alias.update(cx, |input, cx| input.set_text(alias, cx));
        self.state = FlowState::Added(Box::new(account));
        self.pending_focus = true;
        cx.notify();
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

    fn step_color(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = ACCOUNT_COLORS.len() as isize;
        let at = self.color.map_or(0, |at| at as isize + delta);
        self.color = Some(at.rem_euclid(count) as usize);
        cx.notify();
    }

    // ---- keys ----

    /// `enter`: the step's main action.
    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match &self.state {
            FlowState::Form => self.connect(window, cx),
            FlowState::Connecting | FlowState::Starting => {}
            FlowState::NeedsCredentials => self.save_credentials(window, cx),
            FlowState::Waiting(_) => self.reopen_browser(cx),
            FlowState::Failed(_) => self.start_oauth(cx),
            FlowState::Added(_) => self.save_tag(cx),
        }
    }

    fn on_cancel(&mut self, _: &Cancel, _: &mut Window, cx: &mut Context<Self>) {
        if self.state == FlowState::Connecting {
            self.cancel_test(cx);
        } else if !self.back_to_form(cx) {
            cx.emit(DismissEvent);
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let modifiers = event.keystroke.modifiers;
        let primary = crate::keymap::primary_modifier(modifiers);
        let on_root = self.focus_handle.is_focused(window);
        match (&self.state, key) {
            (FlowState::Form, "a") if primary && modifiers.shift => {
                self.set_advanced(!self.advanced, cx);
            }
            (FlowState::Form, "g") if primary && matches!(self.purpose, Purpose::Add) => {
                self.begin_oauth(window, cx);
            }
            (FlowState::Form, "o") if primary && modifiers.shift => {
                if self.provider == MailProvider::Gmail {
                    cx.open_url(GOOGLE_TWO_STEP_URL);
                }
            }
            (FlowState::Form, "o") if primary => {
                if let Some(url) = self.help_url() {
                    cx.open_url(url);
                }
            }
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
            (FlowState::NeedsCredentials, "o") if primary => cx.open_url(CONSOLE_URL),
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
        let MailboxEvent::Service(event) = event else {
            return;
        };
        match (event, &self.state) {
            (ServiceEvent::ConnectionTestProgress { test_id, stage }, FlowState::Connecting)
                if self.running_test() == Some(*test_id) =>
            {
                if !self.passed.contains(stage) {
                    self.passed.push(*stage);
                    cx.notify();
                }
            }
            (ServiceEvent::AccountAdded { flow_id, account }, FlowState::Waiting(flow))
                if *flow_id == flow.flow_id =>
            {
                if self.is_reauth() {
                    let what = match self.purpose {
                        Purpose::Reauthorize(_) => {
                            "can manage filters and the vacation responder now"
                        }
                        _ => "is signed in again",
                    };
                    toast::show(Toast::success(format!("{} {what}", account.email)), cx);
                    // Finished, not abandoned: nothing to cancel on release.
                    self.state = FlowState::Starting;
                    cx.emit(DismissEvent);
                    return;
                }
                toast::show(Toast::success(format!("Added {}", account.email)), cx);
                self.begin_naming(account.clone(), cx);
            }
            (ServiceEvent::AuthFailed { flow_id, message }, FlowState::Waiting(flow))
                if *flow_id == flow.flow_id =>
            {
                self.state = FlowState::Failed(message.clone());
                cx.notify();
            }
            _ => {}
        }
    }

    fn title(&self) -> String {
        match (&self.purpose, &self.state) {
            (_, FlowState::Added(_)) => "Name this account".to_owned(),
            (Purpose::Update(account), _) => format!("Reconnect {}", account.email),
            (Purpose::Reauth(account), _) => format!("Sign in to {} again", account.email),
            (Purpose::Reauthorize(account), _) => {
                format!("Re-authorise {}", account.email)
            }
            (Purpose::Add, FlowState::NeedsCredentials) => "Connect RumoMail to Google".to_owned(),
            (Purpose::Add, FlowState::Starting | FlowState::Waiting(_) | FlowState::Failed(_)) => {
                "Sign in with Google".to_owned()
            }
            (Purpose::Add, _) => "Add account".to_owned(),
        }
    }
}

/// The numbered "how to get an OAuth client" steps (Advanced path).
pub fn credential_steps(cx: &App) -> impl IntoElement {
    numbered(
        &[
            "Open Google Cloud Console and create (or pick) a project.",
            "Enable the Gmail API for it.",
            "Set up the OAuth consent screen and add yourself as a test user.",
            "Create credentials: OAuth client ID, application type \"Desktop app\".",
            "Paste the client ID and client secret below.",
        ],
        cx,
    )
}

/// What a provider asks of the user before a mail app may connect.
pub fn app_password_steps(provider: MailProvider) -> &'static [&'static str] {
    match provider {
        MailProvider::Gmail => &[
            "Turn on 2-Step Verification for your Google account (app passwords need it).",
            "Open myaccount.google.com/apppasswords and create a password for RumoMail.",
            "Paste its 16 letters here. Spaces do not matter.",
        ],
        MailProvider::ICloud => &[
            "Sign in at account.apple.com and open Sign-In and Security.",
            "Create an app-specific password for RumoMail and paste it here.",
        ],
        MailProvider::Fastmail | MailProvider::Yahoo => &[
            "Open your account's security settings.",
            "Create an app password for RumoMail and paste it here.",
        ],
        MailProvider::Other => &[
            "Use the password your provider gives to mail apps (often an app-specific one).",
            "Check the server names under Advanced.",
        ],
    }
}

/// The password field's label for a provider: Google, Fastmail and Yahoo
/// call it an app password, Apple an app-specific password, anyone else
/// just a password.
pub fn password_label(provider: MailProvider) -> &'static str {
    match provider {
        MailProvider::ICloud => "App-specific password",
        MailProvider::Gmail | MailProvider::Fastmail | MailProvider::Yahoo => "App password",
        MailProvider::Other => "Password",
    }
}

/// The password field's placeholder: only Google's is the 16-letter shape.
pub fn password_placeholder(provider: MailProvider) -> &'static str {
    match provider {
        MailProvider::Gmail => "abcd efgh ijkl mnop",
        MailProvider::ICloud => "xxxx-xxxx-xxxx-xxxx",
        MailProvider::Fastmail => "App password from Fastmail",
        MailProvider::Yahoo => "App password from Yahoo",
        MailProvider::Other => "Your mail password",
    }
}

/// The form's first line, in the provider's words.
pub fn password_intro(provider: MailProvider, updating: bool) -> &'static str {
    match (provider, updating) {
        (MailProvider::Other, true) => {
            "Type the new password, or correct the servers under Advanced. RumoMail tests the \
             connection before anything is saved."
        }
        (MailProvider::Other, false) => {
            "All RumoMail needs is your address and the password your provider gives to mail \
             apps. It connects over IMAP and SMTP, always encrypted, and keeps the password in \
             your Keychain."
        }
        (_, true) => {
            "Paste a new app password, or correct the servers under Advanced. RumoMail tests the \
             connection before anything is saved."
        }
        (_, false) => {
            "All RumoMail needs is your address and an app password. It connects over IMAP and \
             SMTP, always encrypted, and keeps the password in your Keychain."
        }
    }
}

/// Which step names the provider's app-password page, and the words in it
/// that are drawn as a link to [`MailProvider::app_password_url`].
pub fn app_password_step_link(provider: MailProvider) -> Option<(usize, &'static str)> {
    match provider {
        MailProvider::Gmail => Some((1, "myaccount.google.com/apppasswords")),
        MailProvider::ICloud => Some((0, "account.apple.com")),
        MailProvider::Fastmail | MailProvider::Yahoo => Some((0, "security settings")),
        MailProvider::Other => None,
    }
}

/// The numbered steps, with the provider's app-password page as a link in
/// the step that names it.
fn password_steps(provider: MailProvider, cx: &App) -> impl IntoElement + use<> {
    let link = app_password_step_link(provider)
        .zip(provider.app_password_url())
        .map(|((index, words), url)| (index, words, url));
    numbered_with_link(app_password_steps(provider), link, cx)
}

fn numbered(steps: &[&'static str], cx: &App) -> impl IntoElement + use<> {
    numbered_with_link(steps, None, cx)
}

fn numbered_with_link(
    steps: &[&'static str],
    link: Option<(usize, &'static str, &'static str)>,
    cx: &App,
) -> impl IntoElement + use<> {
    let theme = Theme::get(cx);
    div()
        .flex()
        .flex_col()
        .gap(space::S1)
        .text_size(text::SM)
        .text_color(theme.text_muted)
        .children(steps.iter().enumerate().map(|(index, step)| {
            div()
                .a11y_text(("step", index), format!("{}. {step}", index + 1))
                .flex()
                .gap(space::S2)
                .child(
                    div()
                        .flex_none()
                        .w(px(14.))
                        .text_color(theme.text_faint)
                        .child(format!("{}.", index + 1)),
                )
                .child(match link {
                    Some((at, words, url)) if at == index && step.contains(words) => {
                        let (before, after) = step.split_once(words).unwrap_or((step, ""));
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_wrap()
                            .child(before)
                            .child(
                                div()
                                    .id(("app-password-link", index))
                                    .role(gpui::Role::Link)
                                    .aria_label(format!("{words}, link"))
                                    .text_color(theme.accent)
                                    .underline()
                                    .cursor_pointer()
                                    .on_click(move |_, _, cx| cx.open_url(url))
                                    .child(words),
                            )
                            .child(after)
                    }
                    _ => div().flex_1().min_w_0().child(*step),
                })
        }))
}

fn elapsed_text(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// How one stage of the live test stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageMark {
    Passed,
    Running,
    Failed,
    Waiting,
}

/// The checklist of a test that passed `passed` and (maybe) failed at
/// `failed`; `running` marks the first stage not yet passed as in progress.
pub fn stage_marks(
    passed: &[ConnectionStage],
    failed: Option<ConnectionStage>,
    running: bool,
) -> Vec<(ConnectionStage, StageMark)> {
    let mut current_given = false;
    ConnectionStage::ALL
        .into_iter()
        .map(|stage| {
            let mark = if passed.contains(&stage) {
                StageMark::Passed
            } else if failed == Some(stage) {
                StageMark::Failed
            } else if running && failed.is_none() && !std::mem::replace(&mut current_given, true) {
                StageMark::Running
            } else {
                StageMark::Waiting
            };
            (stage, mark)
        })
        .collect()
}

impl AddAccountFlow {
    fn render_checklist(&self, running: bool, theme: &Theme) -> impl IntoElement + use<> {
        let failed = self.failure.as_ref().map(|failure| failure.stage);
        div().flex().flex_col().gap(space::S1).children(
            stage_marks(&self.passed, failed, running)
                .into_iter()
                .enumerate()
                .map(|(index, (stage, mark))| {
                    let (icon, color) = match mark {
                        StageMark::Passed => (IconName::Check, theme.success),
                        StageMark::Running => (IconName::Refresh, theme.accent),
                        StageMark::Failed => (IconName::Warning, theme.danger),
                        StageMark::Waiting => (IconName::Dot, theme.text_faint),
                    };
                    div()
                        .a11y_text(
                            ("stage", index),
                            format!(
                                "{}: {}",
                                stage.title(),
                                match mark {
                                    StageMark::Passed => "done",
                                    StageMark::Running => "in progress",
                                    StageMark::Failed => "failed",
                                    StageMark::Waiting => "not started",
                                }
                            ),
                        )
                        .flex()
                        .items_center()
                        .gap(space::S2)
                        .text_size(text::SM)
                        .text_color(match mark {
                            StageMark::Waiting => theme.text_faint,
                            StageMark::Failed => theme.danger,
                            _ => theme.text,
                        })
                        .child(Icon::new(icon).size(px(13.)).color(color))
                        .child(stage.title())
                }),
        )
    }

    fn render_failure(
        &self,
        failure: &ConnectionFailure,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let guidance = failure.kind.guidance(self.provider);
        let first_link = guidance.iter().position(|g| g.url.is_some());
        // Spoken when the test ends: what went wrong, in the same words.
        let mut spoken = failure.kind.message(self.provider).to_string();
        if !failure.detail.is_empty() {
            spoken.push_str(&format!(" The server said: {}", failure.detail));
        }
        a11y::live(div().a11y("add-account-failure", Role::Alert, spoken), true)
            .flex()
            .flex_col()
            .gap(space::S2)
            .p(space::S3)
            .rounded(radius::MD)
            .border_1()
            .border_color(theme.border)
            .bg(theme.surface)
            .child(self.render_checklist(false, theme))
            .child(
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.danger)
                    .child(failure.kind.message(self.provider)),
            )
            .when(!failure.detail.is_empty(), |el| {
                el.child(
                    div()
                        .text_size(text::XS)
                        .text_color(theme.text_faint)
                        .child(format!("The server said: {}", failure.detail)),
                )
            })
            .children(guidance.iter().enumerate().map(|(index, item)| {
                div()
                    .flex()
                    .items_start()
                    .gap(space::S2)
                    .text_size(text::SM)
                    .text_color(theme.text_muted)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(a11y::text(("guidance", index), item.text)),
                    )
                    .when_some(item.url, |el, url| {
                        let button = Button::new(("add-account-guidance", index), "Open")
                            .small()
                            .on_click(cx.listener(move |_, _, _, cx| cx.open_url(url)));
                        el.child(if first_link == Some(index) {
                            button.key(display_keys("cmd-o"))
                        } else {
                            button
                        })
                    })
            }))
    }

    fn render_form(&self, window: &Window, cx: &mut Context<Self>) -> gpui::Div {
        let theme = Theme::get(cx).clone();
        let updating = matches!(self.purpose, Purpose::Update(_));
        let provider = self.provider;
        let password_label = password_label(provider);
        let warning = self.password_warning(cx);
        let art = Illustration::AddAccount.image(theme.dark, window.scale_factor());
        let intro = password_intro(provider, updating);
        let mut form = div()
            .flex()
            .flex_col()
            .gap(space::S3)
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap(space::S4)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .gap(space::S2)
                            .child(
                                div()
                                    .text_color(theme.text_muted)
                                    .child(a11y::text("add-account-intro", intro)),
                            )
                            .child(password_steps(provider, cx)),
                    )
                    // Decorative: the meaning is in the text beside it.
                    .child(img(art).flex_none().w(px(144.)).h(px(108.))),
            )
            .child(TextField::new(&self.email).label("E-mail"))
            .child(
                TextField::new(&self.password)
                    .label(password_label)
                    .invalid(warning.is_some()),
            );
        // The servers may have come from another computer: say who gets the
        // password.
        if updating && !self.advanced && provider == MailProvider::Other {
            let (imap, smtp) = (
                self.servers.imap_host.read(cx),
                self.servers.smtp_host.read(cx),
            );
            let (imap, smtp) = (imap.text().trim(), smtp.text().trim());
            let servers = if imap == smtp {
                imap.to_owned()
            } else {
                format!("{imap} and {smtp}")
            };
            form = form.child(
                div()
                    .text_size(text::SM)
                    .text_color(theme.text_muted)
                    .child(a11y::text(
                        "add-account-servers",
                        format!("The password is sent to {servers}. Change them under Advanced."),
                    )),
            );
        }
        if self.auth == AuthMethod::XOAuth2 {
            form = form.child(
                div()
                    .text_size(text::SM)
                    .text_color(theme.text_muted)
                    .child(gpui::text!(
                        "Signing in with Google's OAuth instead of a password (Advanced)."
                    )),
            );
        }
        if let Some(warning) = warning {
            form = form.child(
                div()
                    .flex()
                    .items_start()
                    .gap(space::S2)
                    .text_size(text::SM)
                    .text_color(theme.warning)
                    .child(
                        Icon::new(IconName::Warning)
                            .size(px(13.))
                            .color(theme.warning),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(a11y::text("add-account-warning", warning)),
                    ),
            );
        }
        if !updating && provider == MailProvider::Gmail {
            form = form.child(
                div()
                    .text_size(text::XS)
                    .text_color(theme.text_faint)
                    .child(gpui::text!(
                        "Addresses on your own domain are treated as Google Workspace. \
                         Using another provider? Set its servers under Advanced."
                    )),
            );
        }
        if self.advanced {
            let auth = self.auth;
            let method = |id: &'static str, label: &'static str, method: AuthMethod| {
                Button::new(id, label)
                    .small()
                    .selected(auth == method)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.auth = method;
                        cx.notify();
                    }))
            };
            form =
                form.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(space::S2)
                        .p(space::S3)
                        .rounded(radius::MD)
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.surface)
                        .child(
                            div()
                                .text_size(text::XS)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.text_faint)
                                .child(gpui::text!("SERVERS")),
                        )
                        .child(
                            div()
                                .flex()
                                .gap(space::S2)
                                .child(
                                    div().flex_1().min_w_0().child(
                                        TextField::new(&self.servers.imap_host).label("IMAP"),
                                    ),
                                )
                                .child(
                                    div().w(px(120.)).child(
                                        TextField::new(&self.servers.imap_port).label("Port"),
                                    ),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .gap(space::S2)
                                .child(
                                    div().flex_1().min_w_0().child(
                                        TextField::new(&self.servers.smtp_host).label("SMTP"),
                                    ),
                                )
                                .child(
                                    div().w(px(120.)).child(
                                        TextField::new(&self.servers.smtp_port).label("Port"),
                                    ),
                                ),
                        )
                        .child(TextField::new(&self.servers.username).label("User"))
                        .child(
                            div()
                                .text_size(text::XS)
                                .text_color(theme.text_faint)
                                .child(gpui::text!(
                                    "Ports 993 and 465 use TLS from the first byte; any other port \
                                 is upgraded with STARTTLS before the password is sent. RumoMail \
                                 never connects without encryption and never skips the \
                                 certificate check."
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(space::S2)
                                .text_size(text::SM)
                                .text_color(theme.text_muted)
                                .child(gpui::text!("Sign in with"))
                                .child(method(
                                    "add-account-auth-password",
                                    "Password",
                                    AuthMethod::Password,
                                ))
                                .child(method(
                                    "add-account-auth-oauth",
                                    "Google OAuth (XOAUTH2)",
                                    AuthMethod::XOAuth2,
                                )),
                        )
                        .when(!updating, |el| {
                            el.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(space::S2)
                                .pt(space::S1)
                                .child(
                                    Button::new(
                                        "add-account-google",
                                        "Sign in with Google (OAuth client required)",
                                    )
                                    .key(display_keys("cmd-g"))
                                    .on_click(cx.listener(
                                        |this, _, window, cx| this.begin_oauth(window, cx),
                                    )),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(text::XS)
                                        .text_color(theme.text_faint)
                                        .child(gpui::text!(
                                            "Uses the Gmail API. Needed only for Gmail filters, \
                                             the vacation responder and label colours in Gmail."
                                        )),
                                ),
                        )
                        }),
                );
        }
        if let Some(failure) = &self.failure {
            form = form.child(self.render_failure(failure, &theme, cx));
        }
        if let Some(problem) = self.problem.clone() {
            form = form.child(a11y::live(
                div()
                    .a11y("add-account-problem", Role::Alert, problem.clone())
                    .text_color(theme.danger)
                    .child(problem),
                true,
            ));
        }
        form
    }

    fn render_naming(&self, account: &Account, cx: &mut Context<Self>) -> gpui::Div {
        let theme = Theme::get(cx).clone();
        let clash = self.chosen_color().and_then(|color| {
            color_clash(color, Some(account.id), self.mailbox.read(cx).accounts())
                .map(|other| other.label().to_owned())
        });
        let hint = match (&clash, self.color_suggested) {
            (Some(other), _) => Some((
                format!("{other} already uses this colour. Pick another to tell them apart."),
                theme.warning,
            )),
            (None, true) => Some((
                "Another account already had this account's colour, so an unused one is \
                 suggested."
                    .to_owned(),
                theme.text_faint,
            )),
            _ => None,
        };
        div()
            .flex()
            .flex_col()
            .gap(space::S3)
            .child(div().text_color(theme.text_muted).child(a11y::text(
                "add-account-syncing",
                format!(
                    "{} is syncing. Give it a short name and a colour so its mail is easy to \
                     tell apart.",
                    account.email
                ),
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
                            .child(gpui::text!("Colour")),
                    )
                    .children(ACCOUNT_COLORS.iter().enumerate().map(|(index, color)| {
                        let active = self.color == Some(index);
                        div()
                            .a11y(
                                ("account-color", index),
                                Role::RadioButton,
                                format!(
                                    "Colour {} of {}, {color}",
                                    index + 1,
                                    ACCOUNT_COLORS.len()
                                ),
                            )
                            .aria_toggled(if active {
                                gpui::Toggled::True
                            } else {
                                gpui::Toggled::False
                            })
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
                            .children(
                                hex_color(color)
                                    .map(|fill| div().size(px(14.)).rounded(radius::FULL).bg(fill)),
                            )
                    }))
                    .child(div().flex_1())
                    .child(KeyHint::new(display_keys("ctrl-p")).subtle())
                    .child(KeyHint::new(display_keys("ctrl-n")).subtle()),
            )
            .when_some(hint, |el, (hint, color)| {
                el.child(
                    div()
                        .text_size(text::SM)
                        .text_color(color)
                        .child(a11y::text("add-account-color-hint", hint)),
                )
            })
    }
}

impl Render for AddAccountFlow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        // Each step keeps the keyboard somewhere useful.
        if std::mem::take(&mut self.pending_focus) {
            let target = Focusable::focus_handle(self, cx);
            window.focus(&target, cx);
        }
        let body = match &self.state {
            FlowState::Form => self.render_form(window, cx),
            FlowState::Connecting => div()
                .flex()
                .flex_col()
                .gap(space::S3)
                .child(div().text_color(theme.text_muted).child(format!(
                    "Testing the connection for {}…",
                    self.email.read(cx).text().trim()
                )))
                .child(self.render_checklist(true, &theme)),
            FlowState::NeedsCredentials => div()
                .flex()
                .flex_col()
                .gap(space::S3)
                .child(div().text_color(theme.text_muted).child(gpui::text!(
                    "Signing in with Google uses an OAuth client that belongs to you. It takes \
                     a few minutes to create one, once. (An app password needs none of this.)"
                )))
                .child(credential_steps(cx))
                .child(TextField::new(&self.client_id).label("Client ID"))
                .child(TextField::new(&self.client_secret).label("Client secret"))
                .child(
                    div()
                        .text_size(text::XS)
                        .text_color(theme.text_faint)
                        .child(gpui::text!(
                            "Saved in ~/Library/Application Support/Romail/config.toml, \
                             readable only by you. RUMOMAIL_GOOGLE_CLIENT_ID and \
                             RUMOMAIL_GOOGLE_CLIENT_SECRET work too."
                        )),
                )
                .when_some(self.problem.clone(), |el, problem| {
                    el.child(a11y::live(
                        div()
                            .a11y("add-account-problem", Role::Alert, problem.clone())
                            .text_color(theme.danger)
                            .child(problem),
                        true,
                    ))
                }),
            FlowState::Starting => div()
                .text_color(theme.text_muted)
                .child(gpui::text!("Starting sign-in…")),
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
                            .child(gpui::text!(
                                "Finish signing in with Google in your browser."
                            ))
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
                            .child(gpui::text!(
                                "RumoMail asks for access to read, send and organise your mail, \
                                 and to manage filters and the vacation responder. This window \
                                 updates when you are done."
                            )),
                    )
                    .when(elapsed >= SLOW_AFTER, |el| {
                        el.child(div().text_size(text::SM).text_color(theme.warning).child(
                            gpui::text!(
                                "Still waiting. If the browser tab is gone, open the page again \
                             or copy the link."
                            ),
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
                        .child(gpui::text!("Sign-in did not finish")),
                )
                .child(
                    div()
                        .text_color(theme.text_muted)
                        .child(a11y::text("add-account-failed", message.clone())),
                ),
            FlowState::Added(account) => {
                let account = (**account).clone();
                self.render_naming(&account, cx)
            }
        };
        let adding = matches!(self.purpose, Purpose::Add);
        let close = |label: &'static str, cx: &mut Context<Self>| {
            Button::new("add-account-close", label)
                .key(display_keys("escape"))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.on_cancel(&Cancel, window, cx);
                }))
        };
        let primary = |label: &'static str, cx: &mut Context<Self>| {
            Button::new("add-account-primary", label)
                .primary()
                .key(display_keys("enter"))
                .on_click(cx.listener(|this, _, window, cx| this.confirm(window, cx)))
        };
        let footer = div().flex().flex_1().items_center().gap(space::S2);
        let footer = match &self.state {
            FlowState::Form => footer
                .child(
                    Button::new("add-account-advanced", "Advanced")
                        .selected(self.advanced)
                        .key(display_keys("cmd-shift-a"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.set_advanced(!this.advanced, cx);
                        })),
                )
                .when_some(self.provider.app_password_url(), |el, url| {
                    el.child(
                        Button::new("add-account-app-passwords", "App passwords page")
                            .key(display_keys("cmd-o"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.open_url(this.help_url().unwrap_or(url));
                            })),
                    )
                })
                .child(div().flex_1())
                .child(close("Cancel", cx))
                .child(primary(
                    if adding { "Connect" } else { "Test and save" },
                    cx,
                )),
            FlowState::Connecting => footer.child(div().flex_1()).child(close("Stop", cx)),
            FlowState::NeedsCredentials => footer
                .child(
                    Button::new("add-account-console", "Open Google Cloud Console")
                        .key(display_keys("cmd-o"))
                        .on_click(cx.listener(|_, _, _, cx| cx.open_url(CONSOLE_URL))),
                )
                .child(div().flex_1())
                .child(close(if adding { "Back" } else { "Cancel" }, cx))
                .child(primary("Save and sign in", cx)),
            FlowState::Starting => footer
                .child(div().flex_1())
                .child(close(if adding { "Back" } else { "Cancel" }, cx)),
            FlowState::Waiting(_) => footer
                .child(
                    Button::new("add-account-copy", "Copy link")
                        .key("C")
                        .on_click(cx.listener(|this, _, _, cx| this.copy_link(cx))),
                )
                .child(div().flex_1())
                .child(close(if adding { "Back" } else { "Cancel" }, cx))
                .child(primary("Open the page again", cx)),
            FlowState::Failed(_) => footer
                .child(div().flex_1())
                .child(close(if adding { "Back" } else { "Close" }, cx))
                .child(primary("Try again", cx)),
            FlowState::Added(_) => footer
                .child(div().flex_1())
                .child(close("Skip", cx))
                .child(primary("Done", cx)),
        };
        div()
            .a11y("add-account", Role::Group, self.title())
            .key_context("AddAccount Modal")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &Confirm, window, cx| this.confirm(window, cx)))
            .on_action(cx.listener(Self::on_cancel))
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
                    .width(px(580.))
                    // The form grows (Advanced, the result of the test):
                    // in a short window it scrolls above the buttons.
                    .scroll(&self.body_scroll)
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
    use rumomail_core::Timestamp;
    use rumomail_core::notify::NotifyRule;

    fn account(id: i64, color: Option<&str>, color_index: u8) -> Account {
        Account {
            connection: Default::default(),
            id: AccountId(id),
            email: format!("a{id}@example.com"),
            display_name: String::new(),
            position: id as u32,
            color_index,
            alias: None,
            color: color.map(str::to_owned),
            notify: NotifyRule::default(),
            signature: String::new(),
            authenticated: true,
            created_at: Timestamp::from_secs(0),
        }
    }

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

    #[test]
    fn the_port_decides_how_encryption_starts_and_it_always_does() {
        assert_eq!(security_for_port(993), TransportSecurity::Tls);
        assert_eq!(security_for_port(465), TransportSecurity::Tls);
        assert_eq!(security_for_port(587), TransportSecurity::StartTls);
        assert_eq!(security_for_port(143), TransportSecurity::StartTls);
        assert_eq!(security_for_port(25), TransportSecurity::StartTls);
    }

    #[test]
    fn the_checklist_follows_the_test() {
        use ConnectionStage::*;
        use StageMark::*;
        let marks = |passed: &[ConnectionStage], failed, running| {
            stage_marks(passed, failed, running)
                .into_iter()
                .map(|(_, mark)| mark)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            marks(&[], None, true),
            [Running, Waiting, Waiting, Waiting, Waiting]
        );
        assert_eq!(
            marks(&[ImapConnect, ImapLogin], None, true),
            [Passed, Passed, Running, Waiting, Waiting]
        );
        assert_eq!(
            marks(&[ImapConnect], Some(ImapLogin), false),
            [Passed, Failed, Waiting, Waiting, Waiting]
        );
        assert_eq!(
            marks(&ConnectionStage::ALL, None, false),
            [Passed, Passed, Passed, Passed, Passed]
        );
    }

    #[test]
    fn a_taken_colour_is_noticed_and_a_free_one_offered() {
        let first = account(1, None, 0);
        let second = account(2, Some(&ACCOUNT_COLORS[1].to_uppercase()), 5);
        let others = vec![first.clone(), second.clone()];
        // Colours are compared whatever their spelling.
        assert_eq!(
            color_clash(ACCOUNT_COLORS[1], None, &others).map(|a| a.id),
            Some(AccountId(2))
        );
        // An account does not clash with itself.
        assert!(color_clash(ACCOUNT_COLORS[1], Some(AccountId(2)), &others).is_none());
        assert!(color_clash("not a colour", None, &others).is_none());
        // Slots 0 and 1 are taken: the next free one is offered.
        assert_eq!(unused_color(&others), Some(2));
        assert_eq!(unused_color(&[]), Some(0));
        let all: Vec<Account> = ACCOUNT_COLORS
            .iter()
            .enumerate()
            .map(|(index, color)| account(index as i64, Some(color), 0))
            .collect();
        assert_eq!(unused_color(&all), None);
    }

    #[test]
    fn every_provider_has_guidance() {
        for provider in [
            MailProvider::Gmail,
            MailProvider::ICloud,
            MailProvider::Fastmail,
            MailProvider::Yahoo,
            MailProvider::Other,
        ] {
            assert!(!app_password_steps(provider).is_empty());
        }
        let gmail = app_password_steps(MailProvider::Gmail).join(" ");
        // Step 2 names the page; those words are drawn as a link to it.
        let (index, words) = app_password_step_link(MailProvider::Gmail).unwrap();
        assert_eq!(index, 1);
        assert!(app_password_steps(MailProvider::Gmail)[1].contains(words));
        assert!(gmail.contains("2-Step Verification"));
        assert!(gmail.contains("myaccount.google.com/apppasswords"));
        assert!(gmail.contains("16"));
        assert!(rumomail_core::account::GOOGLE_APP_PASSWORDS_URL.ends_with("apppasswords"));
    }

    #[test]
    fn non_gmail_providers_get_their_own_password_words() {
        assert_eq!(password_label(MailProvider::Gmail), "App password");
        assert_eq!(
            password_placeholder(MailProvider::Gmail),
            "abcd efgh ijkl mnop"
        );
        for provider in [
            MailProvider::ICloud,
            MailProvider::Fastmail,
            MailProvider::Yahoo,
            MailProvider::Other,
        ] {
            let label = password_label(provider);
            assert!(
                label == "Password" || label.contains("pp") && label.contains("password"),
                "{provider:?}: {label}"
            );
            assert_ne!(password_placeholder(provider), "abcd efgh ijkl mnop");
            assert!(!password_intro(provider, false).contains("16"));
            // Every link points at a step that really contains the words,
            // and only providers with a page get one.
            match (
                app_password_step_link(provider),
                provider.app_password_url(),
            ) {
                (Some((index, words)), Some(_)) => {
                    assert!(app_password_steps(provider)[index].contains(words));
                }
                (None, None) => {}
                other => panic!("{provider:?}: {other:?}"),
            }
        }
        assert_eq!(password_label(MailProvider::Other), "Password");
        assert!(!password_intro(MailProvider::Other, false).contains("app password"));
        assert_eq!(
            password_label(MailProvider::ICloud),
            "App-specific password"
        );
    }
}
