//! How an account is connected, what its backend can do, and the add-account
//! contract (credentials, live connection test, error taxonomy).
//!
//! ## Connection kinds
//!
//! | Kind | Crate | Credentials | Default? |
//! |---|---|---|---|
//! | [`ConnectionKind::ImapSmtp`] | `rumomail-imap` | e-mail + app password (Keychain), or XOAUTH2 | **yes** |
//! | [`ConnectionKind::GmailApi`] | `rumomail-gmail` | OAuth tokens (needs the user's own Google Cloud OAuth client) | advanced |
//!
//! Both kinds implement the same [`crate::backend::MailBackend`] and are
//! driven by the same sync engine and outbox (`rumomail-gmail::sync`), which
//! receives the backend from a [`BackendProvider`]. What differs is described
//! by [`Capabilities`]; the UI and the MCP server hide or disable what a
//! backend cannot do and say why ([`Capabilities::availability`]) instead of
//! failing.
//!
//! ## Secrets
//!
//! An app password is a full-access credential. It exists in exactly three
//! places: the text field while the user types, an [`AppPassword`] in memory
//! while a connection is opened, and the Keychain
//! ([`crate::mcp::SecretStore`], item name [`password_secret_name`]). It is
//! never written to SQLite, `config.toml`, a log line, a process argument,
//! an MCP result, the widget snapshot or a panic message: [`AppPassword`] and
//! [`ConnectionRequest`] have redacting `Debug` impls and deliberately no
//! `Serialize`/`Display`.

use crate::cancel::CancelToken;
use crate::error::{Error, Result};
use crate::ids::HistoryId;
use crate::model::Account;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Connection kind and server settings
// ---------------------------------------------------------------------------

/// Which backend talks to the server for an account.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionKind {
    /// Gmail REST API with OAuth. The serde/`Default` value because accounts
    /// stored before connection kinds existed are all of this kind; **new**
    /// accounts default to [`ConnectionKind::ImapSmtp`] in the UI.
    #[default]
    GmailApi,
    /// IMAP + SMTP over TLS.
    ImapSmtp,
}

impl ConnectionKind {
    pub fn title(self) -> &'static str {
        match self {
            ConnectionKind::GmailApi => "Gmail API (OAuth)",
            ConnectionKind::ImapSmtp => "IMAP / SMTP",
        }
    }
}

/// Well-known mail providers. Decides server defaults and which protocol
/// extensions the IMAP backend expects.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MailProvider {
    /// Gmail and Google Workspace: `X-GM-EXT-1` (labels, thread ids,
    /// message ids, raw search), work from `[Gmail]/All Mail`.
    #[default]
    Gmail,
    ICloud,
    Fastmail,
    Yahoo,
    /// Any other IMAP server: folders are labels, threading is local.
    Other,
}

impl MailProvider {
    pub fn title(self) -> &'static str {
        match self {
            MailProvider::Gmail => "Gmail",
            MailProvider::ICloud => "iCloud Mail",
            MailProvider::Fastmail => "Fastmail",
            MailProvider::Yahoo => "Yahoo Mail",
            MailProvider::Other => "Other (IMAP)",
        }
    }

    /// Where the user creates an app password for this provider.
    pub fn app_password_url(self) -> Option<&'static str> {
        match self {
            MailProvider::Gmail => Some(GOOGLE_APP_PASSWORDS_URL),
            MailProvider::ICloud => Some("https://account.apple.com/account/manage"),
            MailProvider::Fastmail => Some("https://app.fastmail.com/settings/security/apps"),
            MailProvider::Yahoo => Some("https://login.yahoo.com/account/security"),
            MailProvider::Other => None,
        }
    }

    /// The provider a mailbox domain belongs to, when the domain alone says
    /// so. `None` for custom domains (Google Workspace domains included: the
    /// add-account screen assumes Gmail for those and lets "Advanced" change
    /// it).
    pub fn from_domain(domain: &str) -> Option<MailProvider> {
        let domain = domain.trim().trim_end_matches('.').to_ascii_lowercase();
        Some(match domain.as_str() {
            "gmail.com" | "googlemail.com" => MailProvider::Gmail,
            "icloud.com" | "me.com" | "mac.com" => MailProvider::ICloud,
            "fastmail.com" | "fastmail.fm" | "fastmail.net" | "fastmail.org" | "fastmail.co.uk"
            | "fastmail.us" | "fastmail.to" | "fastmail.im" => MailProvider::Fastmail,
            "yahoo.com" | "ymail.com" | "rocketmail.com" => MailProvider::Yahoo,
            _ => return None,
        })
    }
}

/// Where the Gmail add-account guidance sends the user.
pub const GOOGLE_APP_PASSWORDS_URL: &str = "https://myaccount.google.com/apppasswords";
/// Where 2-Step Verification is switched on (a precondition for app passwords).
pub const GOOGLE_TWO_STEP_URL: &str =
    "https://myaccount.google.com/signinoptions/two-step-verification";
/// Where IMAP access is switched on in Gmail's settings.
pub const GMAIL_IMAP_SETTINGS_URL: &str = "https://mail.google.com/mail/u/0/#settings/fwdandpop";

/// How a TCP connection is protected. There is deliberately **no plaintext
/// variant**: an unencrypted IMAP/SMTP session cannot be configured, and
/// certificate validation cannot be switched off.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportSecurity {
    /// TLS from the first byte (IMAP 993, SMTP 465).
    Tls,
    /// Plain greeting, then mandatory `STARTTLS` before anything else is sent
    /// (SMTP 587, IMAP 143). If the server does not offer it the connection
    /// fails with [`ConnectionErrorKind::TlsUnavailable`]; credentials are
    /// never sent in the clear.
    StartTls,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ServerEndpoint {
    pub host: String,
    pub port: u16,
    pub security: TransportSecurity,
}

impl ServerEndpoint {
    pub fn tls(host: &str, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
            security: TransportSecurity::Tls,
        }
    }
    pub fn starttls(host: &str, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
            security: TransportSecurity::StartTls,
        }
    }

    /// `Error::Invalid` (user-presentable) for an empty/implausible host or
    /// port 0.
    pub fn validate(&self, what: &str) -> Result<()> {
        let host = self.host.trim();
        let plausible = !host.is_empty()
            && host.len() <= 253
            && host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'));
        if !plausible {
            return Err(Error::Invalid(format!("Enter the {what} server name.")));
        }
        if self.port == 0 {
            return Err(Error::Invalid(format!("Enter the {what} port.")));
        }
        Ok(())
    }
}

/// How the IMAP/SMTP session authenticates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthMethod {
    /// `AUTHENTICATE PLAIN` / `LOGIN` with an (app) password from the
    /// Keychain.
    #[default]
    Password,
    /// `AUTHENTICATE XOAUTH2` with an OAuth access token from an
    /// [`AccessTokenSource`] (needs the same OAuth client as the Gmail API
    /// path, with the `https://mail.google.com/` scope).
    XOAuth2,
}

/// Non-secret IMAP/SMTP settings of an account. Stored with the account
/// (`Account::connection`); auto-filled by [`ServerSettings::for_email`] and
/// editable under "Advanced" on the add-account screen.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ServerSettings {
    pub provider: MailProvider,
    pub imap: ServerEndpoint,
    pub smtp: ServerEndpoint,
    /// Login name; the full e-mail address for every known provider.
    pub username: String,
    #[serde(default)]
    pub auth: AuthMethod,
}

impl ServerSettings {
    /// Gmail / Google Workspace defaults: `imap.gmail.com:993` and
    /// `smtp.gmail.com:465`, both implicit TLS.
    pub fn gmail(email: &str) -> Self {
        Self {
            provider: MailProvider::Gmail,
            imap: ServerEndpoint::tls("imap.gmail.com", 993),
            smtp: ServerEndpoint::tls("smtp.gmail.com", 465),
            username: email.trim().to_ascii_lowercase(),
            auth: AuthMethod::Password,
        }
    }

    /// Settings for a known provider.
    pub fn for_provider(provider: MailProvider, email: &str) -> Option<Self> {
        let username = email.trim().to_ascii_lowercase();
        let (imap, smtp) = match provider {
            MailProvider::Gmail => return Some(Self::gmail(email)),
            MailProvider::ICloud => (
                ServerEndpoint::tls("imap.mail.me.com", 993),
                ServerEndpoint::starttls("smtp.mail.me.com", 587),
            ),
            MailProvider::Fastmail => (
                ServerEndpoint::tls("imap.fastmail.com", 993),
                ServerEndpoint::tls("smtp.fastmail.com", 465),
            ),
            MailProvider::Yahoo => (
                ServerEndpoint::tls("imap.mail.yahoo.com", 993),
                ServerEndpoint::tls("smtp.mail.yahoo.com", 465),
            ),
            MailProvider::Other => return None,
        };
        Some(Self {
            provider,
            imap,
            smtp,
            username,
            auth: AuthMethod::Password,
        })
    }

    /// Autoconfiguration from the address alone: the provider's settings for
    /// a well-known domain, and **Gmail's for every other domain** (RumoMail is
    /// a Gmail client first; a Workspace address on a custom domain is the
    /// common case, and the connection test tells the user at once when the
    /// guess is wrong). `None` if `email` is not an address.
    pub fn for_email(email: &str) -> Option<Self> {
        let address = crate::model::Address::parse(email)?;
        let domain = address.email.rsplit('@').next()?;
        match MailProvider::from_domain(domain) {
            Some(provider) => Self::for_provider(provider, &address.email),
            None => Some(Self::gmail(&address.email)),
        }
    }

    pub fn validate(&self) -> Result<()> {
        self.imap.validate("IMAP")?;
        self.smtp.validate("SMTP")?;
        if self.username.trim().is_empty() {
            return Err(Error::Invalid("Enter the user name.".into()));
        }
        Ok(())
    }
}

/// An account's connection: the kind plus, for IMAP, its server settings.
/// Stored as JSON in `accounts.connection`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Connection {
    #[default]
    GmailApi,
    ImapSmtp {
        settings: ServerSettings,
    },
}

impl Connection {
    pub fn kind(&self) -> ConnectionKind {
        match self {
            Connection::GmailApi => ConnectionKind::GmailApi,
            Connection::ImapSmtp { .. } => ConnectionKind::ImapSmtp,
        }
    }

    pub fn settings(&self) -> Option<&ServerSettings> {
        match self {
            Connection::GmailApi => None,
            Connection::ImapSmtp { settings } => Some(settings),
        }
    }

    /// The provider behind the account (`Gmail` for the API kind).
    pub fn provider(&self) -> MailProvider {
        self.settings().map_or(MailProvider::Gmail, |s| s.provider)
    }
}

// ---------------------------------------------------------------------------
// Capabilities
// ---------------------------------------------------------------------------

/// A product feature that depends on the backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Feature {
    /// Server-side filters (`settings.filters`): list, create, delete.
    ServerFilters,
    /// Vacation responder (`settings.vacation`).
    VacationResponder,
    /// Writing a label colour to the server (the local colour override always
    /// works).
    RemoteLabelColors,
    /// Server push (IMAP IDLE) instead of polling.
    Push,
    /// Server-side search with Gmail's query syntax.
    GmailSearch,
    /// Several labels per message (Gmail). Without it a "label" is an IMAP
    /// folder and a message has exactly one.
    MultipleLabels,
    /// User labels can be created (snooze and mute need the `Romail/*`
    /// labels).
    UserLabels,
}

impl Feature {
    pub const ALL: [Feature; 7] = [
        Feature::ServerFilters,
        Feature::VacationResponder,
        Feature::RemoteLabelColors,
        Feature::Push,
        Feature::GmailSearch,
        Feature::MultipleLabels,
        Feature::UserLabels,
    ];
}

/// Whether a [`Feature`] can be used for an account, and if not, what to
/// tell the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Availability {
    Available,
    /// The backend could do it but the OAuth grant lacks a scope: offer
    /// "Re-authorise" (`MailService::begin_reauthorize`).
    NeedsReauthorization,
    /// The backend cannot do it. `reason` is a complete, user-presentable
    /// sentence; where there is a local substitute it says so.
    Unsupported {
        reason: &'static str,
    },
}

impl Availability {
    pub fn is_available(self) -> bool {
        self == Availability::Available
    }
}

/// What an account's backend can do. Reported by
/// `MailBackend::capabilities` / `MailService::account_capabilities`; cheap,
/// never touches the network.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Capabilities {
    pub kind: ConnectionKind,
    pub server_filters: bool,
    pub vacation_responder: bool,
    pub remote_label_colors: bool,
    /// The backend implements `MailBackend::wait_for_push`; the worker then
    /// uses it instead of adaptive polling.
    pub push: bool,
    pub gmail_search: bool,
    pub multiple_labels: bool,
    pub user_labels: bool,
    /// Gmail API account whose stored grant lacks `gmail.settings.basic`
    /// (authorised by an older build): `server_filters` and
    /// `vacation_responder` are false until the user re-authorises.
    pub needs_reauthorization: bool,
}

impl Capabilities {
    /// Gmail API with every scope granted.
    pub const fn gmail_api() -> Self {
        Self {
            kind: ConnectionKind::GmailApi,
            server_filters: true,
            vacation_responder: true,
            remote_label_colors: true,
            push: false,
            gmail_search: true,
            multiple_labels: true,
            user_labels: true,
            needs_reauthorization: false,
        }
    }

    /// Gmail API without the settings scope.
    pub const fn gmail_api_without_settings() -> Self {
        Self {
            server_filters: false,
            vacation_responder: false,
            needs_reauthorization: true,
            ..Self::gmail_api()
        }
    }

    /// IMAP/SMTP against `provider`, before the server's `CAPABILITY` answer
    /// is known (the backend refines `push`, e.g. a server without IDLE).
    pub const fn imap(provider: MailProvider) -> Self {
        let gmail = matches!(provider, MailProvider::Gmail);
        Self {
            kind: ConnectionKind::ImapSmtp,
            server_filters: false,
            vacation_responder: false,
            remote_label_colors: false,
            push: true,
            gmail_search: gmail,
            multiple_labels: gmail,
            user_labels: true,
            needs_reauthorization: false,
        }
    }

    /// The static capabilities of an account's connection (no scope or
    /// server knowledge). Services refine this.
    pub fn of(connection: &Connection) -> Self {
        match connection {
            Connection::GmailApi => Self::gmail_api(),
            Connection::ImapSmtp { settings } => Self::imap(settings.provider),
        }
    }

    pub fn supports(&self, feature: Feature) -> bool {
        match feature {
            Feature::ServerFilters => self.server_filters,
            Feature::VacationResponder => self.vacation_responder,
            Feature::RemoteLabelColors => self.remote_label_colors,
            Feature::Push => self.push,
            Feature::GmailSearch => self.gmail_search,
            Feature::MultipleLabels => self.multiple_labels,
            Feature::UserLabels => self.user_labels,
        }
    }

    /// What to show for `feature`: usable, "re-authorise", or a plain
    /// explanation of why it is not there for this kind of account.
    pub fn availability(&self, feature: Feature) -> Availability {
        if self.supports(feature) {
            return Availability::Available;
        }
        let settings_feature =
            matches!(feature, Feature::ServerFilters | Feature::VacationResponder);
        if self.needs_reauthorization && settings_feature {
            return Availability::NeedsReauthorization;
        }
        let reason = match feature {
            Feature::ServerFilters => {
                "Gmail filters can only be managed for accounts connected with \
                 \"Sign in with Google\". This account uses IMAP; blocking a sender \
                 still works, as a rule kept on this Mac."
            }
            Feature::VacationResponder => {
                "The vacation responder can only be changed for accounts connected with \
                 \"Sign in with Google\". For this account, set it in Gmail's own settings."
            }
            Feature::RemoteLabelColors => {
                "Label colours of this account are kept on this Mac only; IMAP has no way \
                 to store them in Gmail."
            }
            Feature::Push => "This account is checked for new mail at intervals.",
            Feature::GmailSearch => {
                "This server does not understand Gmail's search syntax; the search runs \
                 on the mail stored on this Mac."
            }
            Feature::MultipleLabels => {
                "This server stores each message in exactly one folder, so a conversation \
                 can be moved but not given several labels."
            }
            Feature::UserLabels => "This server does not allow creating folders.",
        };
        Availability::Unsupported { reason }
    }
}

impl Account {
    pub fn connection_kind(&self) -> ConnectionKind {
        self.connection.kind()
    }
}

// ---------------------------------------------------------------------------
// Secrets
// ---------------------------------------------------------------------------

/// Name of the [`crate::mcp::SecretStore`] item holding an IMAP/SMTP
/// password: `imap-password:<lower-case e-mail>` (Keychain service
/// [`crate::config::KEYCHAIN_SERVICE`]).
pub fn password_secret_name(email: &str) -> String {
    format!("imap-password:{}", email.trim().to_ascii_lowercase())
}

/// An app password (or ordinary mailbox password) in memory.
///
/// No `Serialize`, no `Display`, redacting `Debug`; the buffer is overwritten
/// when dropped (best effort). Read it with [`AppPassword::expose`] only at
/// the point where it is written to the TLS stream or the Keychain.
#[derive(Clone, PartialEq, Eq)]
pub struct AppPassword(String);

impl AppPassword {
    /// Wrap a password exactly as stored.
    pub fn new(secret: impl Into<String>) -> Self {
        AppPassword(secret.into())
    }

    /// Clean what the user pasted. Surrounding whitespace always goes.
    ///
    /// * **Gmail**: a Google app password is shown as four groups of four
    ///   letters (`abcd efgh ijkl mnop`) and is not case-sensitive, so all
    ///   whitespace is removed and the letters are lower-cased.
    /// * **Any other provider**: the password is sent as typed, inner
    ///   spaces and case included, because the server may care about both.
    ///   The one exception is input that is *exactly* how Google displays
    ///   an app password (four lower-case groups of four letters separated
    ///   by single spaces): a Google Workspace address on a custom domain
    ///   is not recognised as Gmail, and there the spaces are display only.
    ///
    /// `Error::Invalid` when nothing is left.
    pub fn from_user_input(input: &str, provider: MailProvider) -> Result<Self> {
        let trimmed = input.trim();
        let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
        if compact.is_empty() {
            return Err(Error::Invalid("Enter the app password.".into()));
        }
        if provider == MailProvider::Gmail {
            return Ok(AppPassword(compact.to_ascii_lowercase()));
        }
        let groups: Vec<&str> = trimmed.split(' ').collect();
        let displayed_google_password = groups.len() == GOOGLE_APP_PASSWORD_LEN / 4
            && groups
                .iter()
                .all(|g| g.len() == 4 && g.chars().all(|c| c.is_ascii_lowercase()));
        if displayed_google_password {
            Ok(AppPassword(compact))
        } else {
            Ok(AppPassword(trimmed.to_owned()))
        }
    }

    /// Whether this has the shape of a Google app password (16 letters).
    /// A Gmail login with anything else is almost certainly the account
    /// password, which Google rejects for IMAP; the add-account screen warns
    /// before testing.
    pub fn looks_like_google_app_password(&self) -> bool {
        self.0.len() == GOOGLE_APP_PASSWORD_LEN && self.0.chars().all(|c| c.is_ascii_lowercase())
    }

    /// The secret itself. Never log, format or serialise the result.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

/// Length of a Google app password without its display spaces.
pub const GOOGLE_APP_PASSWORD_LEN: usize = 16;

impl fmt::Debug for AppPassword {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AppPassword(<redacted>)")
    }
}

impl Drop for AppPassword {
    fn drop(&mut self) {
        let mut bytes = std::mem::take(&mut self.0).into_bytes();
        bytes.fill(0);
        std::hint::black_box(&bytes);
    }
}

/// Supplies OAuth access tokens for `AUTHENTICATE XOAUTH2`, refreshing them
/// as needed. Implemented by `rumomail-gmail` over its token store and OAuth
/// client; the IMAP crate only sees this trait.
pub trait AccessTokenSource: Send + Sync {
    /// A currently valid access token for `email`. **[network]** when a
    /// refresh is due. `Error::AuthRequired` when the user must sign in
    /// again. The token must not be logged.
    fn access_token(&self, email: &str) -> Result<String>;
}

// ---------------------------------------------------------------------------
// Adding an account: request, live test, errors
// ---------------------------------------------------------------------------

/// What the add-account screen (and "change password") submits.
/// Redacting `Debug`, no `Serialize`.
#[derive(Clone, PartialEq, Eq)]
pub struct ConnectionRequest {
    /// The mailbox address (also the From address).
    pub email: String,
    /// Name for the From header; empty = derive from the address.
    pub display_name: String,
    pub settings: ServerSettings,
    /// Required for [`AuthMethod::Password`]; ignored for XOAUTH2.
    pub password: Option<AppPassword>,
}

impl ConnectionRequest {
    /// The default flow: address + app password, servers auto-filled.
    /// `Error::Invalid` for a bad address or empty password.
    pub fn with_password(email: &str, password_input: &str) -> Result<Self> {
        let settings = ServerSettings::for_email(email)
            .ok_or_else(|| Error::Invalid("Enter your e-mail address.".into()))?;
        let password = AppPassword::from_user_input(password_input, settings.provider)?;
        Ok(Self {
            email: settings.username.clone(),
            display_name: String::new(),
            settings,
            password: Some(password),
        })
    }

    pub fn validate(&self) -> Result<()> {
        if crate::model::Address::parse(&self.email).is_none() {
            return Err(Error::Invalid("Enter your e-mail address.".into()));
        }
        self.settings.validate()?;
        if self.settings.auth == AuthMethod::Password && self.password.is_none() {
            return Err(Error::Invalid("Enter the app password.".into()));
        }
        Ok(())
    }
}

impl fmt::Debug for ConnectionRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectionRequest")
            .field("email", &self.email)
            .field("settings", &self.settings)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// The steps of a connection test, in order. The UI shows them as a
/// checklist that fills in live (`ServiceEvent::ConnectionTestProgress`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionStage {
    /// DNS + TCP + TLS handshake (certificate validated) to the IMAP server.
    ImapConnect,
    /// `LOGIN` / `AUTHENTICATE`.
    ImapLogin,
    /// `CAPABILITY`, `LIST` (special-use folders), selecting the main mailbox.
    ImapMailbox,
    /// DNS + TCP + TLS to the SMTP server.
    SmtpConnect,
    /// `AUTH`. Nothing is sent.
    SmtpLogin,
}

impl ConnectionStage {
    pub const ALL: [ConnectionStage; 5] = [
        ConnectionStage::ImapConnect,
        ConnectionStage::ImapLogin,
        ConnectionStage::ImapMailbox,
        ConnectionStage::SmtpConnect,
        ConnectionStage::SmtpLogin,
    ];

    pub fn title(self) -> &'static str {
        match self {
            ConnectionStage::ImapConnect => "Reaching the mail server",
            ConnectionStage::ImapLogin => "Signing in",
            ConnectionStage::ImapMailbox => "Opening the mailbox",
            ConnectionStage::SmtpConnect => "Reaching the outgoing server",
            ConnectionStage::SmtpLogin => "Signing in for sending",
        }
    }
}

/// Why a connection (test or later sync) failed, by what the user can do
/// about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionErrorKind {
    /// The server rejected the user name / password. For Google this covers
    /// a mistyped app password, a revoked one, and accounts that cannot have
    /// app passwords at all (2-Step Verification off, disabled by the
    /// organisation, Advanced Protection): the server gives the same answer
    /// for all of them, so [`ConnectionErrorKind::guidance`] lists them.
    WrongPassword,
    /// Google recognised the normal account password and asks for an app
    /// password instead.
    AppPasswordRequired,
    /// IMAP is switched off in the mailbox's own settings.
    ImapDisabled,
    /// IMAP is switched off for the whole domain by its administrator.
    ImapDisabledByAdmin,
    /// The provider wants an interactive browser sign-in first (suspicious
    /// sign-in, captcha).
    WebLoginRequired,
    /// XOAUTH2 token rejected or unavailable.
    OAuthRejected,
    /// Too many connections / temporary lock-out; try again later.
    ServerBusy,
    /// Host name does not resolve.
    HostNotFound,
    /// No route, connection refused or reset, device offline.
    Unreachable,
    /// The server did not answer in time.
    Timeout,
    /// The certificate is not valid for the host (expired, wrong name,
    /// untrusted issuer). Never bypassable.
    CertificateInvalid,
    /// The server offers neither TLS nor STARTTLS on that port.
    TlsUnavailable,
    /// The peer does not speak IMAP/SMTP (wrong port?) or sent garbage.
    Protocol,
    /// The server lacks something RumoMail needs (e.g. no `UIDPLUS`).
    MissingServerFeature,
    /// The SMTP server refused the login although IMAP accepted it.
    SmtpRejected,
    /// Stopped by the user.
    Cancelled,
    /// Anything else; `ConnectionFailure::detail` has the server's words.
    Other,
}

impl ConnectionErrorKind {
    /// One precise, user-presentable sentence.
    pub fn message(self, provider: MailProvider) -> &'static str {
        use ConnectionErrorKind::*;
        let google = provider == MailProvider::Gmail;
        match self {
            WrongPassword if google => "Google did not accept this app password.",
            WrongPassword => "The server did not accept this user name and password.",
            AppPasswordRequired => {
                "That is your Google account password. Mail apps need an app password instead."
            }
            ImapDisabled => "IMAP access is switched off for this mailbox.",
            ImapDisabledByAdmin => {
                "IMAP access is switched off for your organisation by its administrator."
            }
            WebLoginRequired => {
                "The provider wants you to sign in once in a web browser before a mail app \
                 may connect."
            }
            OAuthRejected => "The server did not accept the Google sign-in. Sign in again.",
            ServerBusy => "The server is refusing connections for the moment. Try again shortly.",
            HostNotFound => "The server name could not be found. Check it for typing mistakes.",
            Unreachable => "The server could not be reached. Check your network connection.",
            Timeout => "The server did not answer in time.",
            CertificateInvalid => {
                "The server's security certificate is not valid, so RumoMail did not connect."
            }
            TlsUnavailable => {
                "The server does not offer an encrypted connection on this port. RumoMail \
                 never sends a password unencrypted."
            }
            Protocol => "That does not look like a mail server. Check the server name and port.",
            MissingServerFeature => "The mail server is missing a feature RumoMail needs.",
            SmtpRejected => {
                "Reading mail works, but the outgoing server did not accept the sign-in."
            }
            Cancelled => "Cancelled.",
            Other => "The connection failed.",
        }
    }

    /// What to try, most likely first. Shown as a short list under the
    /// message; each entry may carry a link the user can open.
    pub fn guidance(self, provider: MailProvider) -> &'static [Guidance] {
        use ConnectionErrorKind::*;
        if provider != MailProvider::Gmail {
            return match self {
                WrongPassword | AppPasswordRequired | SmtpRejected => &[Guidance {
                    text: "Most providers need an app-specific password for mail apps. \
                           Create one in your account's security settings and paste it here.",
                    url: None,
                }],
                _ => &[],
            };
        }
        match self {
            WrongPassword | SmtpRejected => &[
                Guidance {
                    text: "Paste the 16-letter app password again (spaces do not matter). \
                           Each app password is shown only once; create a new one if unsure.",
                    url: Some(GOOGLE_APP_PASSWORDS_URL),
                },
                Guidance {
                    text: "App passwords exist only while 2-Step Verification is on.",
                    url: Some(GOOGLE_TWO_STEP_URL),
                },
                Guidance {
                    text: "Work or school accounts: the organisation may have disabled app \
                           passwords (the page above then says the setting is not \
                           available). Ask your administrator, or use \"Sign in with \
                           Google\" under Advanced.",
                    url: None,
                },
            ],
            AppPasswordRequired => &[
                Guidance {
                    text: "Create an app password and paste it here instead.",
                    url: Some(GOOGLE_APP_PASSWORDS_URL),
                },
                Guidance {
                    text: "If that page is not available, turn on 2-Step Verification first.",
                    url: Some(GOOGLE_TWO_STEP_URL),
                },
            ],
            ImapDisabled => &[Guidance {
                text: "In Gmail on the web: Settings, \"Forwarding and POP/IMAP\", enable IMAP.",
                url: Some(GMAIL_IMAP_SETTINGS_URL),
            }],
            ImapDisabledByAdmin => &[Guidance {
                text: "Ask your administrator to allow IMAP, or use \"Sign in with Google\" \
                       under Advanced.",
                url: None,
            }],
            WebLoginRequired => &[Guidance {
                text: "Sign in to Gmail in your browser, then test again.",
                url: Some("https://mail.google.com/"),
            }],
            _ => &[],
        }
    }

    /// Whether trying again later without changing anything can work (the
    /// sync engine maps these to `Error::Network`-style backoff).
    pub fn is_transient(self) -> bool {
        matches!(
            self,
            ConnectionErrorKind::ServerBusy
                | ConnectionErrorKind::HostNotFound
                | ConnectionErrorKind::Unreachable
                | ConnectionErrorKind::Timeout
        )
    }

    /// Whether the stored credentials are no good (account goes
    /// "sign in again").
    pub fn needs_credentials(self) -> bool {
        matches!(
            self,
            ConnectionErrorKind::WrongPassword
                | ConnectionErrorKind::AppPasswordRequired
                | ConnectionErrorKind::OAuthRejected
        )
    }
}

/// One suggestion under a connection error.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Guidance {
    pub text: &'static str,
    /// Opened only when the user clicks it.
    pub url: Option<&'static str>,
}

/// Classify the text of a failed IMAP `LOGIN`/`AUTHENTICATE` (the `NO`/`BAD`
/// line without the tag). Matching is on response codes and loose phrases,
/// because providers reword these lines; the phrases are the ones Gmail has
/// been documented to send, **not verified against a live server here**.
pub fn classify_login_failure(server_text: &str) -> ConnectionErrorKind {
    let t = server_text.to_ascii_lowercase();
    let has = |needle: &str| t.contains(needle);
    if has("application-specific password") || has("app password required") {
        ConnectionErrorKind::AppPasswordRequired
    } else if has("disabled for your domain") || has("contact your domain administrator") {
        ConnectionErrorKind::ImapDisabledByAdmin
    } else if has("not enabled for imap") || has("imap access is disabled") {
        ConnectionErrorKind::ImapDisabled
    } else if has("log in via your web browser") || has("web login required") {
        ConnectionErrorKind::WebLoginRequired
    } else if has("too many simultaneous connections")
        || has("[unavailable]")
        || has("[inuse]")
        || has("[limit]")
        || has("temporary system error")
        || has("try again later")
    {
        ConnectionErrorKind::ServerBusy
    } else if has("[authenticationfailed]")
        || has("[authorizationfailed]")
        || has("invalid credentials")
        || has("authentication failed")
        || has("login failed")
        || has("username and password not accepted")
        || has("535")
    {
        ConnectionErrorKind::WrongPassword
    } else {
        ConnectionErrorKind::Other
    }
}

/// A failed step. `detail` is the server's own text (or the TLS/IO error),
/// cut to [`ConnectionFailure::MAX_DETAIL_CHARS`] and with control characters
/// removed; it never contains the password (servers do not echo it, and the
/// client never formats its own command into errors).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionFailure {
    pub stage: ConnectionStage,
    pub kind: ConnectionErrorKind,
    pub detail: String,
}

impl ConnectionFailure {
    pub const MAX_DETAIL_CHARS: usize = 300;

    pub fn new(stage: ConnectionStage, kind: ConnectionErrorKind, detail: &str) -> Self {
        let detail: String = detail
            .chars()
            .filter(|c| !c.is_control())
            .take(Self::MAX_DETAIL_CHARS)
            .collect();
        Self {
            stage,
            kind,
            detail: detail.trim().to_owned(),
        }
    }

    /// The matching crate-level error, for backends that hit the same
    /// failure outside a test (sync, outbox).
    pub fn into_error(self, provider: MailProvider) -> Error {
        let message = self.kind.message(provider).to_owned();
        if self.kind.needs_credentials() {
            Error::AuthRequired {
                account_id: None,
                message,
            }
        } else if self.kind.is_transient() {
            Error::Network(message)
        } else if self.kind == ConnectionErrorKind::Cancelled {
            Error::Cancelled
        } else {
            Error::Auth(message)
        }
    }
}

/// What the server turned out to support (shown under "Advanced" after a
/// successful test, and logged without any credential).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerProfile {
    /// `X-GM-EXT-1`: Gmail labels, thread ids, message ids, raw search.
    pub gmail_extensions: bool,
    pub condstore: bool,
    pub qresync: bool,
    pub idle: bool,
    pub special_use: bool,
    pub uidplus: bool,
    pub move_ext: bool,
    /// Messages in the main mailbox (`[Gmail]/All Mail`, else INBOX).
    pub messages_total: u64,
}

/// Result of `MailService::test_connection`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionReport {
    /// Stages that completed, in order.
    pub passed: Vec<ConnectionStage>,
    /// `None` = everything passed and the account can be added.
    pub failure: Option<ConnectionFailure>,
    pub server: Option<ServerProfile>,
}

impl ConnectionReport {
    pub fn ok(&self) -> bool {
        self.failure.is_none()
    }

    pub fn failed(passed: Vec<ConnectionStage>, failure: ConnectionFailure) -> Self {
        Self {
            passed,
            failure: Some(failure),
            server: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Opaque sync cursor
// ---------------------------------------------------------------------------

/// A backend's incremental-sync position. Opaque to the engine and the
/// store, which only persist it (`SyncState::cursor`) and hand it back to
/// `MailBackend::changes_since`.
///
/// * Gmail API: the decimal history id ([`SyncCursor::gmail_history`]).
/// * IMAP: whatever `rumomail-imap` needs (UIDVALIDITY, HIGHESTMODSEQ,
///   UIDNEXT per synced mailbox), encoded by that crate.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SyncCursor(pub String);

impl SyncCursor {
    pub fn gmail_history(id: HistoryId) -> Self {
        SyncCursor(id.0.to_string())
    }

    /// The history id of a Gmail API cursor; `None` for any other cursor.
    pub fn as_gmail_history(&self) -> Option<HistoryId> {
        self.0.parse::<u64>().ok().map(HistoryId)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

// ---------------------------------------------------------------------------
// BackendProvider
// ---------------------------------------------------------------------------

/// Builds the [`crate::backend::MailBackend`] of one connection kind and
/// owns that kind's credentials. The service (`rumomail-gmail`) holds one
/// provider per [`ConnectionKind`] and asks it for a backend whenever it
/// starts an account's worker; `rumomail-app` registers the IMAP provider.
///
/// Implemented by `rumomail-imap` (`ImapProvider`) and by `rumomail-gmail` for
/// the API kind.
pub trait BackendProvider: Send + Sync + 'static {
    fn kind(&self) -> ConnectionKind;

    /// Capabilities of `account` (static knowledge plus whatever the
    /// provider has learnt from the server or the token's scopes). No
    /// network.
    fn capabilities(&self, account: &Account) -> Capabilities;

    /// A backend for a stored account. Does not connect yet; the first call
    /// on the backend does. `Error::AuthRequired` when the credential is
    /// missing from the secret store.
    fn open(&self, account: &Account) -> Result<Arc<dyn crate::backend::MailBackend>>;

    /// Try `request` against the real servers without storing anything:
    /// connect, validate the certificate, sign in to IMAP, inspect the
    /// mailbox, sign in to SMTP. **[network]**; bounded by a timeout per
    /// stage and by `cancel`. `on_stage` is called as each stage passes.
    /// Failures are reported in the result, not as `Err`.
    fn test_connection(
        &self,
        request: &ConnectionRequest,
        cancel: &CancelToken,
        on_stage: &mut dyn FnMut(ConnectionStage),
    ) -> ConnectionReport;

    /// Persist the credential of `request` for `request.email` (Keychain).
    /// Called after a successful test, before the account row is inserted,
    /// and again by "change password".
    fn store_credentials(&self, request: &ConnectionRequest) -> Result<()>;

    /// Forget an account: close its connections and delete its credential.
    /// Missing credentials are `Ok`.
    fn forget(&self, account: &Account) -> Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autoconfig_for_known_and_custom_domains() {
        let g = ServerSettings::for_email(" Ada@Gmail.com ").unwrap();
        assert_eq!(g.provider, MailProvider::Gmail);
        assert_eq!(g.imap, ServerEndpoint::tls("imap.gmail.com", 993));
        assert_eq!(g.smtp, ServerEndpoint::tls("smtp.gmail.com", 465));
        assert_eq!(g.username, "ada@gmail.com");
        assert_eq!(g.auth, AuthMethod::Password);

        let i = ServerSettings::for_email("a@icloud.com").unwrap();
        assert_eq!(i.provider, MailProvider::ICloud);
        assert_eq!(i.smtp.security, TransportSecurity::StartTls);
        assert_eq!(i.smtp.port, 587);

        let f = ServerSettings::for_email("a@fastmail.com").unwrap();
        assert_eq!(f.imap.host, "imap.fastmail.com");

        // A custom domain is assumed to be Google Workspace.
        let w = ServerSettings::for_email("ada@lovelace.example").unwrap();
        assert_eq!(w.provider, MailProvider::Gmail);
        assert_eq!(w.imap.host, "imap.gmail.com");

        assert!(ServerSettings::for_email("not an address").is_none());
        assert!(ServerSettings::for_provider(MailProvider::Other, "a@b.c").is_none());
        assert!(g.validate().is_ok());
        let mut bad = g.clone();
        bad.imap.host = "imap gmail com".into();
        assert!(bad.validate().is_err());
        bad = g;
        bad.smtp.port = 0;
        assert!(bad.validate().is_err());
    }

    #[test]
    fn app_password_input_is_cleaned_and_never_printed() {
        let p =
            AppPassword::from_user_input("  abcd efgh\tIJKL mnop \n", MailProvider::Gmail).unwrap();
        assert_eq!(p.expose(), "abcdefghijklmnop");
        assert!(p.looks_like_google_app_password());
        assert_eq!(format!("{p:?}"), "AppPassword(<redacted>)");

        // Exactly how Google displays one is recognised whatever provider
        // was guessed (a Workspace address on a custom domain).
        let p = AppPassword::from_user_input("abcd efgh ijkl mnop", MailProvider::Other).unwrap();
        assert_eq!(p.expose(), "abcdefghijklmnop");
        // Anything else on a non-Gmail server is sent as typed: such
        // servers are case-sensitive and may allow spaces.
        for typed in [
            "HorseBatteryStap",
            "QwErTyUiOpAsDfGh",
            "ABCD EFGH IJKL MNOP",
            "abcdefgh ijklmnop",
            "abcd  efgh ijkl mnop",
            "My Secret Pass Phrase",
        ] {
            for provider in [MailProvider::Other, MailProvider::Fastmail] {
                let p = AppPassword::from_user_input(typed, provider).unwrap();
                assert_eq!(p.expose(), typed, "{provider:?}");
            }
        }
        // On Gmail the same input is a Google app password in capitals.
        let p = AppPassword::from_user_input("ABCD EFGH IJKL MNOP", MailProvider::Gmail).unwrap();
        assert_eq!(p.expose(), "abcdefghijklmnop");
        // Other passwords keep their inner spaces and case.
        let p = AppPassword::from_user_input(" Correct Horse 9 ", MailProvider::Fastmail).unwrap();
        assert_eq!(p.expose(), "Correct Horse 9");
        assert!(!p.looks_like_google_app_password());
        assert!(AppPassword::from_user_input("   ", MailProvider::Gmail).is_err());

        let request =
            ConnectionRequest::with_password("ada@gmail.com", "abcd efgh ijkl mnop").unwrap();
        assert!(request.validate().is_ok());
        let dbg = format!("{request:?}");
        assert!(!dbg.contains("abcdefghijklmnop"), "{dbg}");
        assert!(dbg.contains("<redacted>"));
        assert!(dbg.contains("imap.gmail.com"));
        assert!(ConnectionRequest::with_password("nope", "x").is_err());
        assert_eq!(
            password_secret_name(" Ada@Gmail.com"),
            "imap-password:ada@gmail.com"
        );
    }

    #[test]
    fn login_failures_are_classified() {
        use ConnectionErrorKind::*;
        for (text, kind) in [
            (
                "NO [AUTHENTICATIONFAILED] Invalid credentials (Failure)",
                WrongPassword,
            ),
            (
                "NO [ALERT] Application-specific password required: \
                 https://support.google.com/accounts/answer/185833 (Failure)",
                AppPasswordRequired,
            ),
            (
                "NO [ALERT] Your account is not enabled for IMAP use. Please visit your \
                 Gmail settings page and enable your account for IMAP access. (Failure)",
                ImapDisabled,
            ),
            (
                "NO [ALERT] IMAP access is disabled for your domain. Please contact your \
                 domain administrator for questions about this feature. (Failure)",
                ImapDisabledByAdmin,
            ),
            (
                "NO [ALERT] Please log in via your web browser: \
                 https://support.google.com/mail/accounts/answer/78754 (Failure)",
                WebLoginRequired,
            ),
            (
                "NO [ALERT] Too many simultaneous connections. (Failure)",
                ServerBusy,
            ),
            ("NO [UNAVAILABLE] Temporary System Error", ServerBusy),
            ("NO LOGIN failed.", WrongPassword),
            (
                "535-5.7.8 Username and Password not accepted.",
                WrongPassword,
            ),
            ("BAD Command not understood", Other),
        ] {
            assert_eq!(classify_login_failure(text), kind, "{text}");
        }
    }

    #[test]
    fn every_error_has_a_message_and_google_errors_have_links() {
        use ConnectionErrorKind::*;
        let all = [
            WrongPassword,
            AppPasswordRequired,
            ImapDisabled,
            ImapDisabledByAdmin,
            WebLoginRequired,
            OAuthRejected,
            ServerBusy,
            HostNotFound,
            Unreachable,
            Timeout,
            CertificateInvalid,
            TlsUnavailable,
            Protocol,
            MissingServerFeature,
            SmtpRejected,
            Cancelled,
            Other,
        ];
        for kind in all {
            for provider in [MailProvider::Gmail, MailProvider::Other] {
                assert!(!kind.message(provider).is_empty());
            }
        }
        let wrong = WrongPassword.guidance(MailProvider::Gmail);
        assert_eq!(wrong[0].url, Some(GOOGLE_APP_PASSWORDS_URL));
        assert!(wrong.iter().any(|g| g.text.contains("organisation")));
        assert!(wrong.iter().any(|g| g.url == Some(GOOGLE_TWO_STEP_URL)));
        assert_eq!(
            ImapDisabled.guidance(MailProvider::Gmail)[0].url,
            Some(GMAIL_IMAP_SETTINGS_URL)
        );
        assert!(Timeout.guidance(MailProvider::Gmail).is_empty());
        assert_eq!(WrongPassword.guidance(MailProvider::Fastmail).len(), 1);

        assert!(Timeout.is_transient() && !Timeout.needs_credentials());
        assert!(WrongPassword.needs_credentials() && !WrongPassword.is_transient());
        assert!(!CertificateInvalid.is_transient());
    }

    #[test]
    fn failures_are_sanitised_and_map_to_errors() {
        let long = format!("NO\r\n\u{7}{}", "x".repeat(1000));
        let f = ConnectionFailure::new(
            ConnectionStage::ImapLogin,
            ConnectionErrorKind::WrongPassword,
            &long,
        );
        assert_eq!(
            f.detail.chars().count(),
            ConnectionFailure::MAX_DETAIL_CHARS
        );
        assert!(!f.detail.contains('\r'));
        assert!(f.clone().into_error(MailProvider::Gmail).needs_reauth());
        let net = ConnectionFailure::new(
            ConnectionStage::ImapConnect,
            ConnectionErrorKind::Unreachable,
            "",
        );
        assert!(net.into_error(MailProvider::Gmail).is_transient());
        let tls = ConnectionFailure::new(
            ConnectionStage::ImapConnect,
            ConnectionErrorKind::CertificateInvalid,
            "",
        );
        let e = tls.into_error(MailProvider::Gmail);
        assert!(!e.is_transient() && !e.needs_reauth());
        let report = ConnectionReport::failed(vec![ConnectionStage::ImapConnect], f);
        assert!(!report.ok());
        assert!(ConnectionStage::ALL.iter().all(|s| !s.title().is_empty()));
    }

    #[test]
    fn capabilities_by_kind() {
        let api = Capabilities::of(&Connection::GmailApi);
        assert!(
            Feature::ALL
                .iter()
                .all(|f| api.supports(*f) || *f == Feature::Push)
        );
        assert!(!api.push);

        let imap = Capabilities::of(&Connection::ImapSmtp {
            settings: ServerSettings::gmail("a@gmail.com"),
        });
        assert!(imap.push && imap.gmail_search && imap.multiple_labels && imap.user_labels);
        for feature in [
            Feature::ServerFilters,
            Feature::VacationResponder,
            Feature::RemoteLabelColors,
        ] {
            assert!(!imap.supports(feature));
            match imap.availability(feature) {
                Availability::Unsupported { reason } => assert!(reason.ends_with('.')),
                other => panic!("{feature:?}: {other:?}"),
            }
        }
        assert!(imap.availability(Feature::Push).is_available());

        let plain = Capabilities::imap(MailProvider::Fastmail);
        assert!(!plain.gmail_search && !plain.multiple_labels);

        let old = Capabilities::gmail_api_without_settings();
        assert_eq!(
            old.availability(Feature::ServerFilters),
            Availability::NeedsReauthorization
        );
        assert_eq!(
            old.availability(Feature::VacationResponder),
            Availability::NeedsReauthorization
        );
        assert!(old.availability(Feature::RemoteLabelColors).is_available());
    }

    #[test]
    fn connection_json_and_cursor() {
        assert_eq!(
            serde_json::to_string(&Connection::GmailApi).unwrap(),
            r#"{"kind":"gmail_api"}"#
        );
        let imap = Connection::ImapSmtp {
            settings: ServerSettings::gmail("a@gmail.com"),
        };
        let json = serde_json::to_string(&imap).unwrap();
        assert!(json.starts_with(r#"{"kind":"imap_smtp","settings":{"provider":"gmail""#));
        assert!(json.contains(r#""security":"tls""#));
        assert_eq!(serde_json::from_str::<Connection>(&json).unwrap(), imap);
        assert_eq!(imap.kind(), ConnectionKind::ImapSmtp);
        assert_eq!(Connection::default().kind(), ConnectionKind::GmailApi);
        assert_eq!(Connection::GmailApi.provider(), MailProvider::Gmail);

        let c = SyncCursor::gmail_history(HistoryId(42));
        assert_eq!(c.as_str(), "42");
        assert_eq!(c.as_gmail_history(), Some(HistoryId(42)));
        assert_eq!(SyncCursor("{\"v\":1}".into()).as_gmail_history(), None);
        assert_eq!(serde_json::to_string(&c).unwrap(), "\"42\"");
    }
}
