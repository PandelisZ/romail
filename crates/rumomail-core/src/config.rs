//! Configuration: file locations, Google OAuth client, endpoints, AI and
//! sync tuning.
//!
//! Precedence, lowest to highest: built-in defaults, `config.toml`,
//! environment variables. Nothing here contains credentials by default: the
//! OAuth client id/secret are always supplied by the user.
//!
//! ```toml
//! # ~/Library/Application Support/Romail/config.toml
//! [google]
//! client_id = "1234-abc.apps.googleusercontent.com"
//! client_secret = "GOCSPX-..."
//!
//! [ai]
//! enabled = true
//! # roder_path = "/Users/me/.local/bin/roder"
//! # model = "roder/<provider>/<model_id>"
//!
//! [sync]
//! poll_interval_secs = 30
//! undo_send_secs = 5
//!
//! [ui]
//! theme = "dark"
//!
//! [mcp]                      # built-in MCP server, see `crate::mcp`
//! enabled = false
//! port = 47800
//! read_only = false
//! send = "ask"               # "allow" | "ask" | "deny"
//! trash = "ask"
//! delete_label = "ask"
//!
//! [notifications]            # see `crate::notify`
//! enabled = true
//! [notifications.quiet_hours]
//! enabled = false
//! start_minute = 1320        # 22:00
//! end_minute = 420           # 07:00
//!
//! [otp]                      # one-time codes, see `crate::otp`
//! enabled = true
//! auto_copy = true
//! auto_clear_secs = 60
//! post_action = "none"       # "none" | "mark_read" | "archive"
//!
//! [notch]
//! enabled = true
//! ```

use crate::error::{Error, Result};
use crate::keys::KeymapOverrides;
use crate::mcp::McpConfig;
use crate::notify::NotificationConfig;
use crate::otp::OtpConfig;
use crate::platform::NotchConfig;
use crate::snooze::SnoozeConfig;
use crate::syncpolicy::{BackfillPolicy, PollingPolicy};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Environment variable names (all optional).
pub mod env {
    /// Google OAuth client id.
    pub const GOOGLE_CLIENT_ID: &str = "RUMOMAIL_GOOGLE_CLIENT_ID";
    /// Google OAuth client secret.
    pub const GOOGLE_CLIENT_SECRET: &str = "RUMOMAIL_GOOGLE_CLIENT_SECRET";
    /// Gmail REST base URL (default `https://gmail.googleapis.com`).
    pub const GMAIL_API_BASE: &str = "RUMOMAIL_GMAIL_API_BASE";
    /// OAuth authorization endpoint.
    pub const OAUTH_AUTH_URL: &str = "RUMOMAIL_OAUTH_AUTH_URL";
    /// OAuth token endpoint.
    pub const OAUTH_TOKEN_URL: &str = "RUMOMAIL_OAUTH_TOKEN_URL";
    /// OAuth revocation endpoint.
    pub const OAUTH_REVOKE_URL: &str = "RUMOMAIL_OAUTH_REVOKE_URL";
    /// Directory for the database, attachments and config (overrides the
    /// platform default).
    pub const DATA_DIR: &str = "RUMOMAIL_DATA_DIR";
    /// Path of the `roder` binary.
    pub const RODER_PATH: &str = "RUMOMAIL_RODER_PATH";
    /// Roder model reference.
    pub const AI_MODEL: &str = "RUMOMAIL_AI_MODEL";
    /// Loopback port of the built-in MCP server.
    pub const MCP_PORT: &str = "RUMOMAIL_MCP_PORT";

    /// Prefix of every variable RumoMail reads.
    pub const PREFIX: &str = "RUMOMAIL_";
    /// Prefix the same variables had before the rename to RumoMail (0.2.x
    /// was called Romail). Users, scripts and the MCP client configurations
    /// they pasted may still set these, so each variable is also read under
    /// its old name when the new one is not set.
    pub const LEGACY_PREFIX: &str = "ROMAIL_";

    /// The pre-rename name of `name` (`RUMOMAIL_X` -> `ROMAIL_X`); `None`
    /// for a name without the [`PREFIX`].
    pub fn legacy_name(name: &str) -> Option<String> {
        name.strip_prefix(PREFIX)
            .map(|rest| format!("{LEGACY_PREFIX}{rest}"))
    }

    /// [`std::env::var_os`] of `name`, else of its [`legacy_name`].
    pub fn var_os(name: &str) -> Option<std::ffi::OsString> {
        std::env::var_os(name).or_else(|| legacy_name(name).and_then(std::env::var_os))
    }

    /// [`std::env::var`] of `name`, else of its [`legacy_name`] (same
    /// errors, so call sites read exactly as with `std::env::var`).
    pub fn var_result(name: &str) -> Result<String, std::env::VarError> {
        match std::env::var(name) {
            Err(std::env::VarError::NotPresent) => match legacy_name(name) {
                Some(old) => std::env::var(old),
                None => Err(std::env::VarError::NotPresent),
            },
            other => other,
        }
    }

    /// [`var_result`] as an `Option` (the shape `AppConfig::load_from`
    /// takes).
    pub fn var(name: &str) -> Option<String> {
        var_result(name).ok()
    }
}

pub const DEFAULT_GMAIL_API_BASE: &str = "https://gmail.googleapis.com";
pub const DEFAULT_OAUTH_AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub const DEFAULT_OAUTH_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const DEFAULT_OAUTH_REVOKE_URL: &str = "https://oauth2.googleapis.com/revoke";
/// Read, send, drafts, label changes, trash. Excludes permanent deletion.
pub const DEFAULT_GMAIL_SCOPE: &str = "https://www.googleapis.com/auth/gmail.modify";
/// Filters and the vacation responder (`users.settings.*`). `rumomail-gmail`
/// requests it together with its other default scopes
/// (`oauth::DEFAULT_SCOPES`, used whenever `GoogleConfig::scopes` is left at
/// its built-in value); accounts authorised before that lack it (see
/// `account::Capabilities::needs_reauthorization`).
pub const GMAIL_SETTINGS_SCOPE: &str = "https://www.googleapis.com/auth/gmail.settings.basic";
/// Full mailbox access over IMAP/SMTP with `XOAUTH2`. Only requested when an
/// account is connected as IMAP **with OAuth** (`account::AuthMethod::XOAuth2`);
/// never needed for app passwords.
pub const GMAIL_IMAP_SCOPE: &str = "https://mail.google.com/";
/// Keychain service of the secrets RumoMail stores (OAuth tokens, app
/// passwords, the MCP token): generic-password items in the user's login
/// Keychain (file-based, no access group), account = the secret's name.
pub const KEYCHAIN_SERVICE: &str = "com.rumomail.app";

/// Keychain service Romail 0.2.x stored the same secrets under (its bundle
/// identifier). **Stored-data identifier, kept:** the items stay where they
/// are and are read when [`KEYCHAIN_SERVICE`] has no item of that name yet;
/// the value read is then copied to [`KEYCHAIN_SERVICE`]. The copy is an
/// item RumoMail created, so macOS never asks about it again, and the
/// question about the old item (its access list trusts Romail's signature,
/// not RumoMail's) comes up at most once per item. The Windows credential
/// store keeps this name as its prefix (no access lists there). See
/// `docs/RENAME.md`.
pub const LEGACY_KEYCHAIN_SERVICE: &str = "sh.roder.romail";

/// Name of the data folder under `~/Library/Application Support`.
///
/// **Legacy, kept on purpose:** the product was called Romail when this
/// folder was created, and the user chose to keep their data folder (and
/// every file name in it: `romail.db`, `config.toml`, `ui-state.json`,
/// `themes/`, `canvas/`, `widget-snapshot.json`) where it is after the
/// rename to RumoMail. Do not rename.
pub const LEGACY_DATA_FOLDER: &str = "Romail";

/// Where RumoMail keeps its files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    /// Root directory; created on demand.
    pub data_dir: PathBuf,
}

impl Paths {
    /// `$RUMOMAIL_DATA_DIR`, else `~/Library/Application Support/Romail`.
    pub fn default_location() -> Result<Paths> {
        if let Some(dir) = env::var_os(env::DATA_DIR).filter(|v| !v.is_empty()) {
            return Ok(Paths {
                data_dir: PathBuf::from(dir),
            });
        }
        let base = dirs::data_dir()
            .ok_or_else(|| Error::Config("cannot determine the user data directory".into()))?;
        Ok(Paths {
            data_dir: base.join(LEGACY_DATA_FOLDER),
        })
    }

    pub fn at(data_dir: impl Into<PathBuf>) -> Paths {
        Paths {
            data_dir: data_dir.into(),
        }
    }

    /// The same layout rooted in a `demo` subdirectory, so demo mode never
    /// touches real mail data.
    pub fn demo(&self) -> Paths {
        Paths {
            data_dir: self.data_dir.join("demo"),
        }
    }

    pub fn config_file(&self) -> PathBuf {
        self.data_dir.join("config.toml")
    }
    /// `romail.db`: a legacy name kept with the data folder
    /// ([`LEGACY_DATA_FOLDER`]).
    pub fn database_file(&self) -> PathBuf {
        self.data_dir.join("romail.db")
    }
    /// Downloaded attachments: `attachments/<account>/<message>/<file>`.
    pub fn attachments_dir(&self) -> PathBuf {
        self.data_dir.join("attachments")
    }
    /// File-backed token store used by tests and demo mode only.
    pub fn tokens_file(&self) -> PathBuf {
        self.data_dir.join("tokens.json")
    }
    /// File-backed secret store (app passwords of the **mock** IMAP server)
    /// used by tests and demo mode only; 0600. Real passwords only ever go
    /// to the Keychain.
    pub fn secrets_file(&self) -> PathBuf {
        self.data_dir.join("secrets.json")
    }
    pub fn logs_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }
    /// Where the widget snapshot goes when no App Group container is
    /// available (unsigned/ad-hoc builds); see `crate::platform`.
    pub fn widget_snapshot_fallback(&self) -> PathBuf {
        self.data_dir.join(crate::platform::WIDGET_SNAPSHOT_FILE)
    }
    /// **(Round 4)** Canvas files: `canvas/`.
    pub fn canvas_dir(&self) -> PathBuf {
        self.data_dir.join("canvas")
    }
    /// **(Round 4)** The canvas engine's own SQLite file (block documents,
    /// runs, the actions log). Separate from `romail.db` so the mail cache
    /// can be cleared or rebuilt without touching the user's canvases.
    pub fn canvas_database_file(&self) -> PathBuf {
        self.canvas_dir().join("canvas.db")
    }
    /// **(Round 4)** Parent of the per-canvas shell workspaces
    /// (`canvas/workspaces/<doc-id>/`), the Roder app-server's root.
    pub fn canvas_workspaces_dir(&self) -> PathBuf {
        self.canvas_dir().join("workspaces")
    }
    /// **(Round 4)** The avatar cache (`rumomail-avatars`): an index database
    /// plus ready-to-draw bitmaps per slot size.
    pub fn avatar_cache_dir(&self) -> PathBuf {
        self.data_dir.join("avatars")
    }
    /// Remote images of mail shown as designed (full HTML), as fetched:
    /// one file per URL (named by its SHA-256), trimmed oldest first.
    pub fn mail_image_cache_dir(&self) -> PathBuf {
        self.data_dir.join("mail-images")
    }

    /// What the heartbeat has learned, as plain Markdown the user can read
    /// and edit: `USER.md`, `MEMORY.md`, `HEARTBEAT.md`, `HEARTBEAT-LOG.md`
    /// and one `YYYY-MM-DD.md` note per day (`crate::learn`).
    pub fn memory_dir(&self) -> PathBuf {
        self.data_dir.join("memory")
    }

    /// Custom user theme files (`<name>.toml`), discovered alongside the
    /// built-in themes.
    pub fn themes_dir(&self) -> PathBuf {
        self.data_dir.join("themes")
    }

    /// Create `data_dir` (and parents) if needed.
    pub fn ensure(&self) -> Result<()> {
        std::fs::create_dir_all(&self.data_dir)?;
        Ok(())
    }

    /// The user's own data directory: `~/Library/Application Support/Romail`
    /// of the signed-in account, with the home folder taken from the
    /// password database rather than `$HOME` or `RUMOMAIL_DATA_DIR` (both of
    /// which any process that starts RumoMail can set).
    pub fn user_data_dir() -> Option<PathBuf> {
        Some(
            account_home()?
                .join("Library")
                .join("Application Support")
                .join(LEGACY_DATA_FOLDER),
        )
    }

    /// Whether this is [`Paths::user_data_dir`] (compared after resolving
    /// symbolic links).
    pub fn is_user_data_dir(&self) -> bool {
        let Some(user) = Paths::user_data_dir() else {
            return false;
        };
        let resolve = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        resolve(&self.data_dir) == resolve(&user)
    }

    /// The Keychain service for secrets of this data directory (account
    /// app passwords, OAuth tokens, the MCP token).
    ///
    /// The user's own data directory gets [`KEYCHAIN_SERVICE`]. Any other
    /// directory gets a service of its own (`com.rumomail.app.dir-<hash>`).
    /// Keychain items trust RumoMail's code signature, not its arguments:
    /// without this, a signed RumoMail started with `--data-dir` pointing
    /// at a folder someone else prepared (accounts and servers of their
    /// choosing) would read the user's real passwords and tokens without
    /// any prompt.
    pub fn keychain_service(&self) -> String {
        self.service_under(KEYCHAIN_SERVICE)
    }

    /// The same, under [`LEGACY_KEYCHAIN_SERVICE`]: where Romail 0.2.x kept
    /// this directory's secrets (`sh.roder.romail` for the user's own
    /// directory, `sh.roder.romail.dir-<hash>` for any other).
    pub fn legacy_keychain_service(&self) -> String {
        self.service_under(LEGACY_KEYCHAIN_SERVICE)
    }

    fn service_under(&self, base: &str) -> String {
        if self.is_user_data_dir() {
            return base.to_owned();
        }
        let resolved = self
            .data_dir
            .canonicalize()
            .unwrap_or_else(|_| self.data_dir.clone());
        // FNV-1a: a stable name per directory, not a secret.
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in resolved.to_string_lossy().as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        format!("{base}.dir-{hash:016x}")
    }
}

/// The home folder of the account this process runs as, from the password
/// database.
#[cfg(unix)]
fn account_home() -> Option<PathBuf> {
    use std::ffi::{CStr, OsStr};
    use std::os::unix::ffi::OsStrExt;
    let mut buf = vec![0 as libc::c_char; 16 * 1024];
    // SAFETY: `passwd` is plain old data; all-zero is a valid value to be
    // overwritten by `getpwuid_r`.
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: every pointer is valid for the call: `entry` and `result` are
    // locals, `buf` is a live buffer of the length passed. `getuid` cannot
    // fail.
    let rc = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            &mut entry,
            buf.as_mut_ptr(),
            buf.len(),
            &mut result,
        )
    };
    if rc != 0 || result.is_null() || entry.pw_dir.is_null() {
        return None;
    }
    // SAFETY: on success `pw_dir` points at a NUL-terminated string inside
    // `buf`, which outlives this borrow.
    let dir = unsafe { CStr::from_ptr(entry.pw_dir) };
    let dir = PathBuf::from(OsStr::from_bytes(dir.to_bytes()));
    (!dir.as_os_str().is_empty()).then_some(dir)
}

#[cfg(not(unix))]
fn account_home() -> Option<PathBuf> {
    dirs::home_dir()
}

/// Google OAuth client and endpoints. Endpoints are overridable so the whole
/// stack can run against the mock server.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GoogleConfig {
    pub client_id: Option<String>,
    /// Installed-app "secret" (Google requires it in the token request even
    /// with PKCE). Never logged.
    pub client_secret: Option<String>,
    pub api_base_url: String,
    pub auth_url: String,
    pub token_url: String,
    pub revoke_url: String,
    pub scopes: Vec<String>,
}

impl Default for GoogleConfig {
    fn default() -> Self {
        Self {
            client_id: None,
            client_secret: None,
            api_base_url: DEFAULT_GMAIL_API_BASE.into(),
            auth_url: DEFAULT_OAUTH_AUTH_URL.into(),
            token_url: DEFAULT_OAUTH_TOKEN_URL.into(),
            revoke_url: DEFAULT_OAUTH_REVOKE_URL.into(),
            scopes: vec![DEFAULT_GMAIL_SCOPE.into()],
        }
    }
}

impl std::fmt::Debug for GoogleConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GoogleConfig")
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "<redacted>"),
            )
            .field("api_base_url", &self.api_base_url)
            .field("auth_url", &self.auth_url)
            .field("token_url", &self.token_url)
            .field("revoke_url", &self.revoke_url)
            .field("scopes", &self.scopes)
            .finish()
    }
}

impl GoogleConfig {
    /// The client id, or a `Config` error explaining how to provide one.
    pub fn require_client_id(&self) -> Result<&str> {
        self.client_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                Error::Config(format!(
                    "No Google OAuth client configured. Add a Desktop-app OAuth client id and \
                 secret in Settings, in config.toml under [google], or via {} / {}.",
                    env::GOOGLE_CLIENT_ID,
                    env::GOOGLE_CLIENT_SECRET
                ))
            })
    }

    pub fn is_configured(&self) -> bool {
        self.require_client_id().is_ok()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiConfig {
    pub enabled: bool,
    /// Explicit path to `roder`; otherwise `~/.local/bin/roder`, then `$PATH`.
    pub roder_path: Option<PathBuf>,
    /// Roder model reference (`roder/<provider>/<model_id>`); `None` = Roder's
    /// default.
    pub model: Option<String>,
    /// Hard cap on one request's run time.
    pub timeout_secs: u64,
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            roder_path: None,
            model: None,
            timeout_secs: 120,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncConfig {
    /// Fixed poll interval of the first releases. **No longer used by the
    /// worker**, which takes its interval from [`SyncConfig::polling`]
    /// (`syncpolicy::PollingPolicy`); kept so existing config files load.
    pub poll_interval_secs: u64,
    /// Threads per `threads.list` page during the initial sync and backfill.
    pub page_size: u32,
    /// The cap of the first releases (5,000 conversations). **No longer a
    /// limit**: how much mail is kept is [`SyncConfig::backfill`] / the
    /// per-account policy. Kept so existing config files load; a non-default
    /// value is ignored.
    pub initial_sync_max_threads: u32,
    /// How many of the newest conversations the initial sync downloads
    /// before it declares the account usable (`initial_sync_done`) and hands
    /// over to the background backfill.
    pub initial_sync_threads: u32,
    /// Default "how much mail to keep" for accounts without their own policy
    /// (`MailService::set_backfill_policy`).
    pub backfill: BackfillPolicy,
    /// Backfill pages (of `page_size` conversations) per worker cycle.
    pub backfill_pages_per_cycle: u32,
    /// Pause between backfill cycles, so the backfill never competes with
    /// the outbox, incremental sync or on-demand fetches.
    pub backfill_pause_ms: u64,
    /// Adaptive polling for accounts without push; see `syncpolicy`.
    pub polling: PollingPolicy,
    /// Concurrent HTTP requests per account (Gmail API).
    pub max_concurrency: u32,
    /// IMAP connections per account, **including** the one held in IDLE
    /// (2..=5; Gmail allows 15 per account across all clients).
    pub imap_connections: u32,
    /// Delay before a queued send actually leaves ("Undo send").
    pub undo_send_secs: u64,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            poll_interval_secs: 30,
            page_size: 100,
            initial_sync_max_threads: 5000,
            initial_sync_threads: 500,
            backfill: BackfillPolicy::default(),
            backfill_pages_per_cycle: 2,
            backfill_pause_ms: 1500,
            polling: PollingPolicy::default(),
            max_concurrency: 8,
            imap_connections: 3,
            undo_send_secs: 5,
        }
    }
}

impl SyncConfig {
    /// `imap_connections` forced into its accepted range.
    pub fn imap_pool_size(&self) -> usize {
        self.imap_connections.clamp(2, 5) as usize
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    /// `"dark"`, `"light"` or `"system"`.
    pub theme: String,
    /// Active colour theme id (one of the built-in themes such as
    /// `"default"`, `"paper"`, `"nord"`, `"forest"`, `"rose-pine"`, or the
    /// stem of a `.toml` file in `themes/`). `None` uses `"default"`.
    #[serde(alias = "palette", alias = "preset")]
    pub theme_name: Option<String>,
    /// Optional UI font family override (applies on top of the active theme).
    /// `None` uses the theme's font (or macOS `.SystemUIFont`).
    pub font_ui: Option<String>,
    /// Optional monospace font family override (code blocks, addresses, keys).
    /// `None` uses the theme's monospace font (or `Menlo`).
    pub font_mono: Option<String>,
    /// Reading body font size in pixels (12..=20; default 14).
    pub font_size: u32,
    /// Window translucency (the glass sidebar and chrome): `None` follows
    /// the system's "Reduce transparency" setting, `Some(false)` forces the
    /// solid fallback, `Some(true)` forces glass.
    pub translucency: Option<bool>,
    /// `None` follows the system's "Increase contrast" setting.
    pub high_contrast: Option<bool>,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            theme: "system".into(),
            theme_name: None,
            font_ui: None,
            font_mono: None,
            font_size: 14,
            translucency: None,
            high_contrast: None,
        }
    }
}

/// **(Round 4, R1/R2)** `[reading]`: how message bodies are shown.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReadingConfig {
    /// "Prefer plain text": render the `text/plain` part whenever a message
    /// has one (default off: the HTML part wins unless degenerate). Wins
    /// over [`ReadingConfig::full_html`] when the message has a plain part.
    pub prefer_plain_text: bool,
    /// "Show emails as designed (full HTML)": HTML mail is laid out by an
    /// HTML/CSS engine (litehtml, `rumomail-html`) and drawn by the app, as
    /// its sender designed it. Nothing in it runs and no link is followed
    /// without a click. **On by default** (user decision), also for a
    /// config file written before the key existed; off shows the readable
    /// renderer (text restyled for reading, no remote images).
    pub full_html: bool,
    /// "Load remote images": let a message shown as designed load its
    /// `http(s)` images (HTTPS only, `http` upgraded; never cookies). **On
    /// by default** (user decision); off blocks every remote load. The
    /// readable renderer never loads remote images either way.
    #[serde(alias = "full_html_remote_images")]
    pub load_remote_images: bool,
    /// "Darken emails in dark mode": in the dark appearance, a message
    /// shown as designed has its colours remapped for a dark page (light
    /// backgrounds dark, dark text light, brand colours kept, images never
    /// inverted; `rumomail_html::dark`). **On by default**; light mode is
    /// never touched. A sender can be kept in its original colours from
    /// the reader's toolbar (remembered on this Mac, `ui-state.json`).
    pub darken_emails: bool,
    /// **Home**: with no conversation open, the reader shows a compact
    /// Canvas for today (greeting, the briefing's summary, Ask, suggested
    /// actions, who is waiting on you and on whom you are waiting) instead
    /// of an empty pane. On by default; the keys below hide its sections.
    pub home: bool,
    /// Home shows the briefing's summary ("Prepared at 08:02").
    pub home_summary: bool,
    /// Home shows the Ask field and the suggested actions.
    pub home_suggestions: bool,
    /// Home lists the briefing's "Needs you" conversations.
    pub home_waiting_on_you: bool,
    /// Home lists conversations waiting for someone else's reply.
    pub home_waiting_on_them: bool,
}

impl Default for ReadingConfig {
    fn default() -> Self {
        Self {
            prefer_plain_text: false,
            full_html: true,
            load_remote_images: true,
            darken_emails: true,
            home: true,
            home_summary: true,
            home_suggestions: true,
            home_waiting_on_you: true,
            home_waiting_on_them: true,
        }
    }
}

impl ReadingConfig {
    pub fn render_options(&self) -> crate::model::RenderOptions {
        crate::model::RenderOptions {
            prefer_plain: self.prefer_plain_text,
        }
    }
}

/// **(Round 4)** `[avatars]`: profile pictures (`rumomail-avatars`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AvatarConfig {
    /// Look pictures up on the network (BIMI over DNS + HTTPS, Gravatar,
    /// sender-domain icons, the Google profile photo). **On by default**
    /// (user decision, 2026-12-19); one clearly worded switch turns it off.
    /// Pictures found in the mail itself and in macOS Contacts do not
    /// depend on it.
    pub remote_lookups: bool,
    /// Read the macOS Contacts card for an address (asks for the system
    /// permission the first time it is needed).
    pub contacts: bool,
    /// Draw a picture at the start of each thread-list row (Comfortable
    /// density; Compact rows never show one). Display only: changing it
    /// looks nothing up again.
    pub in_list: bool,
}

impl Default for AvatarConfig {
    fn default() -> Self {
        Self {
            remote_lookups: true,
            contacts: true,
            in_list: true,
        }
    }
}

/// `[list]`: how the conversation list is laid out.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ListConfig {
    /// Split the list into day sections ("Today", "Yesterday",
    /// "Friday 18 December", then months) with a small header above each.
    /// **On by default**, also for a config file written before the key
    /// existed. Display only.
    pub day_headers: bool,
}

impl Default for ListConfig {
    fn default() -> Self {
        Self { day_headers: true }
    }
}

/// `[sidebar]`: the order of the sidebar's mailboxes and which of its
/// entries are hidden. Entries are named by stable keys the app defines
/// (`"inbox"`, `"snoozed"`, `"canvas"`, `"account:ada@example.com"`), never
/// by their display names, so renaming or translating them keeps the
/// layout. Keys the app no longer knows are ignored; entries missing from
/// `order` (new ones) take their default place.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SidebarConfig {
    /// The user's order of the entries that can be reordered; empty is the
    /// default order.
    pub order: Vec<String>,
    /// Entries left out of the sidebar. They stay reachable through their
    /// shortcuts, "Show hidden" and Settings › Sidebar.
    pub hidden: Vec<String>,
    /// Sections folded to their header, by title in lower case.
    pub folded: Vec<String>,
}

impl SidebarConfig {
    pub fn is_folded(&self, section: &str) -> bool {
        self.folded.iter().any(|s| *s == section.to_lowercase())
    }

    pub fn set_folded(&mut self, section: &str, folded: bool) {
        let section = section.to_lowercase();
        self.folded.retain(|s| *s != section);
        if folded {
            self.folded.push(section);
        }
    }

    pub fn is_hidden(&self, key: &str) -> bool {
        self.hidden.iter().any(|k| k == key)
    }

    /// Hide or show `key`. Returns whether anything changed.
    pub fn set_hidden(&mut self, key: &str, hidden: bool) -> bool {
        match (hidden, self.is_hidden(key)) {
            (true, false) => {
                self.hidden.push(key.to_owned());
                true
            }
            (false, true) => {
                self.hidden.retain(|k| k != key);
                true
            }
            _ => false,
        }
    }

    /// The entries of `defaults` in the user's order (see [`arrange`]).
    pub fn arranged(&self, defaults: &[&str]) -> Vec<String> {
        arrange(defaults, &self.order)
    }

    /// Back to the default order with nothing hidden.
    pub fn reset(&mut self) {
        self.order.clear();
        self.hidden.clear();
    }
}

/// `defaults` (the entries that exist, in their default order) arranged in
/// the `saved` order. Saved keys that are not in `defaults` are dropped
/// (and duplicates); an entry the saved order does not mention (a new
/// mailbox) goes right after the nearest entry that comes before it by
/// default, or first if none does.
pub fn arrange(defaults: &[&str], saved: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(defaults.len());
    for key in saved {
        if defaults.contains(&key.as_str()) && !out.contains(key) {
            out.push(key.clone());
        }
    }
    for (index, key) in defaults.iter().enumerate() {
        if out.iter().any(|k| k == key) {
            continue;
        }
        let at = defaults[..index]
            .iter()
            .rev()
            .find_map(|before| out.iter().position(|k| k == before))
            .map_or(0, |position| position + 1);
        out.insert(at, (*key).to_owned());
    }
    out
}

/// Move `key` one place up (`delta < 0`) or down among the entries
/// `visible` says are shown: it jumps over hidden entries, so the move is
/// always one the user can see. `None` when it is already at that end (or
/// not in `order`).
pub fn move_by(
    order: &[String],
    key: &str,
    delta: isize,
    visible: impl Fn(&str) -> bool,
) -> Option<Vec<String>> {
    let from = order.iter().position(|k| k == key)?;
    let neighbour = if delta < 0 {
        order[..from].iter().rposition(|k| visible(k))?
    } else {
        from + 1 + order[from + 1..].iter().position(|k| visible(k))?
    };
    let target = order[neighbour].clone();
    move_to(order, key, &target, delta > 0)
}

/// Move `key` to just before `target` (or just after it, `after`): what a
/// drop does. `None` when that changes nothing or either key is unknown.
pub fn move_to(order: &[String], key: &str, target: &str, after: bool) -> Option<Vec<String>> {
    if key == target {
        return None;
    }
    let from = order.iter().position(|k| k == key)?;
    let mut out = order.to_vec();
    let moved = out.remove(from);
    let at = out.iter().position(|k| k == target)? + usize::from(after);
    out.insert(at, moved);
    (out != order).then_some(out)
}

/// The whole configuration. `Serialize` writes exactly what `config.toml`
/// holds; `paths` and `demo` are runtime-only.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub google: GoogleConfig,
    pub ai: AiConfig,
    pub sync: SyncConfig,
    pub ui: UiConfig,
    pub mcp: McpConfig,
    pub notifications: NotificationConfig,
    pub otp: OtpConfig,
    pub notch: NotchConfig,
    /// `[snooze]`: what the snooze presets mean.
    pub snooze: SnoozeConfig,
    /// `[keymap]`: user key bindings (action id -> keystrokes); see
    /// `crate::keys`.
    pub keymap: KeymapOverrides,
    /// **(Round 4)** `[reading]`: body rendering preferences.
    pub reading: ReadingConfig,
    /// **(Round 4)** `[avatars]`: profile pictures.
    pub avatars: AvatarConfig,
    /// **(Round 4)** `[canvas]`: Canvas and its agent.
    pub canvas: crate::canvas::CanvasConfig,
    /// **(Round 4)** `[updates]`: Sparkle.
    pub updates: crate::update::UpdateConfig,
    /// `[sidebar]`: mailbox order and hidden entries.
    pub sidebar: SidebarConfig,
    /// `[list]`: the conversation list's layout (day sections).
    pub list: ListConfig,
    /// `[heartbeat]`: the periodic learning turn (`crate::learn`).
    pub heartbeat: crate::learn::HeartbeatConfig,
    /// `[learning]`: the activity log, automation and the Roder pass.
    pub learning: crate::learn::LearningConfig,
    /// `[channels]`: sorting the Inbox into channels (`crate::channels`).
    pub channels: crate::channels::ChannelsConfig,
    #[serde(skip)]
    pub paths: Paths,
    /// `rumomail --demo`: accounts come from the in-process mock Gmail server.
    #[serde(skip)]
    pub demo: bool,
}

impl Default for Paths {
    /// A relative `./rumomail-data` directory. Real code should use
    /// [`Paths::default_location`] or [`Paths::at`]; this exists so
    /// `AppConfig::default()` is infallible.
    fn default() -> Self {
        Paths {
            data_dir: PathBuf::from("rumomail-data"),
        }
    }
}

impl AppConfig {
    /// Load for normal runs: default paths, `config.toml` if present, then
    /// the process environment.
    pub fn load() -> Result<AppConfig> {
        let paths = Paths::default_location()?;
        Self::load_from(paths, env::var)
    }

    /// Load with explicit paths and an injectable environment (tests).
    /// A missing config file is fine; a malformed one is `Error::Config`.
    pub fn load_from(paths: Paths, env_var: impl Fn(&str) -> Option<String>) -> Result<AppConfig> {
        let file = paths.config_file();
        let mut config = match std::fs::read_to_string(&file) {
            Ok(text) => Self::from_toml(&text)
                .map_err(|e| Error::Config(format!("{}: {e}", file.display())))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => AppConfig::default(),
            Err(e) => return Err(Error::Config(format!("{}: {e}", file.display()))),
        };
        config.paths = paths;
        config.apply_env(env_var);
        Ok(config)
    }

    /// Parse the TOML text of a config file (unknown keys are ignored,
    /// missing ones take defaults).
    pub fn from_toml(text: &str) -> std::result::Result<AppConfig, String> {
        toml::from_str::<AppConfig>(text).map_err(|e| e.to_string())
    }

    /// Serialise to TOML (what [`AppConfig::save`] writes).
    pub fn to_toml(&self) -> Result<String> {
        toml::to_string_pretty(self).map_err(|e| Error::Config(e.to_string()))
    }

    /// Overlay environment variables (empty values are ignored).
    pub fn apply_env(&mut self, env_var: impl Fn(&str) -> Option<String>) {
        let get = |name: &str| {
            env_var(name)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        if let Some(v) = get(env::GOOGLE_CLIENT_ID) {
            self.google.client_id = Some(v);
        }
        if let Some(v) = get(env::GOOGLE_CLIENT_SECRET) {
            self.google.client_secret = Some(v);
        }
        if let Some(v) = get(env::GMAIL_API_BASE) {
            self.google.api_base_url = v.trim_end_matches('/').to_owned();
        }
        if let Some(v) = get(env::OAUTH_AUTH_URL) {
            self.google.auth_url = v;
        }
        if let Some(v) = get(env::OAUTH_TOKEN_URL) {
            self.google.token_url = v;
        }
        if let Some(v) = get(env::OAUTH_REVOKE_URL) {
            self.google.revoke_url = v;
        }
        if let Some(v) = get(env::RODER_PATH) {
            self.ai.roder_path = Some(PathBuf::from(v));
        }
        if let Some(v) = get(env::AI_MODEL) {
            self.ai.model = Some(v);
        }
        if let Some(port) = get(env::MCP_PORT).and_then(|v| v.parse::<u16>().ok())
            && port != 0
        {
            self.mcp.port = port;
        }
    }

    /// Write `config.toml` atomically (temp file + rename) with mode 0600,
    /// since it may hold the OAuth client secret.
    pub fn save(&self) -> Result<()> {
        self.paths.ensure()?;
        let target = self.paths.config_file();
        let tmp = target.with_extension("toml.tmp");
        write_private(&tmp, self.to_toml()?.as_bytes())?;
        std::fs::rename(&tmp, &target)?;
        Ok(())
    }
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn defaults_have_no_credentials_and_point_at_google() {
        let c = AppConfig::default();
        assert_eq!(c.google.client_id, None);
        assert_eq!(c.google.client_secret, None);
        assert!(!c.google.is_configured());
        assert_eq!(c.google.api_base_url, "https://gmail.googleapis.com");
        assert_eq!(c.google.scopes, vec![DEFAULT_GMAIL_SCOPE.to_string()]);
        assert!(c.ai.enabled);
        assert!(!c.demo);
        let err = c.google.require_client_id().unwrap_err();
        assert!(matches!(err, Error::Config(ref m) if m.contains("RUMOMAIL_GOOGLE_CLIENT_ID")));
    }

    /// `[reading]`: full HTML and its remote images default on, and a
    /// config written before the settings existed gets them on too.
    #[test]
    fn full_html_is_on_by_default_and_round_trips() {
        let reading = ReadingConfig::default();
        assert!(reading.full_html);
        assert!(reading.load_remote_images);
        assert!(reading.darken_emails);
        assert!(!reading.prefer_plain_text);
        assert_eq!(AppConfig::default().reading, reading);

        // Old configs: no new keys, or no `[reading]` at all.
        let old: AppConfig = toml::from_str("[reading]\nprefer_plain_text = true\n").unwrap();
        assert!(old.reading.prefer_plain_text);
        assert!(old.reading.full_html);
        assert!(old.reading.load_remote_images);
        assert!(old.reading.darken_emails);
        // Home and its sections default on for a config written before
        // they existed.
        assert!(old.reading.home && old.reading.home_summary && old.reading.home_suggestions);
        assert!(old.reading.home_waiting_on_you && old.reading.home_waiting_on_them);
        // The key this setting had before it was renamed still loads.
        let renamed: AppConfig =
            toml::from_str("[reading]\nfull_html_remote_images = false\n").unwrap();
        assert!(!renamed.reading.load_remote_images);
        let none: AppConfig = toml::from_str("").unwrap();
        assert_eq!(none.reading, ReadingConfig::default());

        let chosen = ReadingConfig {
            prefer_plain_text: false,
            full_html: false,
            load_remote_images: false,
            darken_emails: false,
            home: false,
            home_summary: true,
            home_suggestions: false,
            home_waiting_on_you: true,
            home_waiting_on_them: false,
        };
        let config = AppConfig {
            reading: chosen.clone(),
            ..AppConfig::default()
        };
        let text = toml::to_string(&config).unwrap();
        assert!(text.contains("full_html = false"), "{text}");
        assert!(text.contains("load_remote_images = false"), "{text}");
        assert!(text.contains("home = false"), "{text}");
        assert!(text.contains("darken_emails = false"), "{text}");
        let back: AppConfig = toml::from_str(&text).unwrap();
        assert_eq!(back.reading, chosen);
    }

    /// `[list] day_headers` is on unless a config turns it off; a file
    /// written before the key existed loads with it on.
    #[test]
    fn day_headers_default_on_and_old_configs_load() {
        let old: AppConfig = toml::from_str("[reading]\nfull_html = false\n").unwrap();
        assert!(old.list.day_headers);
        let off: AppConfig = toml::from_str("[list]\nday_headers = false\n").unwrap();
        assert!(!off.list.day_headers);
        let text = toml::to_string(&off).unwrap();
        assert!(
            text.contains("[list]") && text.contains("day_headers = false"),
            "{text}"
        );
    }

    /// Only the user's own data directory reaches the existing Keychain
    /// items; every other directory has a service of its own. (Names are
    /// computed only; no Keychain item is touched.)
    #[test]
    fn keychain_items_are_scoped_to_the_data_directory() {
        let user = Paths::user_data_dir().expect("the account has a home folder");
        assert!(user.ends_with("Library/Application Support/Romail"));
        assert_eq!(Paths::at(&user).keychain_service(), KEYCHAIN_SERVICE);
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let service_a = Paths::at(a.path()).keychain_service();
        assert_ne!(service_a, KEYCHAIN_SERVICE);
        assert!(service_a.starts_with("com.rumomail.app.dir-"));
        // Romail 0.2.x named the same directory's items with the same hash.
        assert_eq!(
            Paths::at(a.path()).legacy_keychain_service(),
            service_a.replace(KEYCHAIN_SERVICE, LEGACY_KEYCHAIN_SERVICE)
        );
        assert_eq!(
            Paths::at(&user).legacy_keychain_service(),
            "sh.roder.romail"
        );
        assert_eq!(service_a, Paths::at(a.path()).keychain_service(), "stable");
        assert_ne!(service_a, Paths::at(b.path()).keychain_service());
        assert!(!Paths::at(a.path()).is_user_data_dir());
        // The demo folder inside the user's directory is not the user's.
        assert_ne!(Paths::at(&user).demo().keychain_service(), KEYCHAIN_SERVICE);
        // A symbolic link names the directory it points at.
        #[cfg(unix)]
        {
            let link = b.path().join("link");
            std::os::unix::fs::symlink(a.path(), &link).unwrap();
            assert_eq!(Paths::at(&link).keychain_service(), service_a);
        }
    }

    #[test]
    fn missing_file_gives_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let c = AppConfig::load_from(Paths::at(dir.path()), |_| None).unwrap();
        assert_eq!(c.google, GoogleConfig::default());
        assert_eq!(c.paths.data_dir, dir.path());
        assert_eq!(c.paths.database_file(), dir.path().join("romail.db"));
        assert_eq!(
            c.paths.demo().database_file(),
            dir.path().join("demo").join("romail.db")
        );
    }

    #[test]
    fn file_then_env_precedence() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            r#"
            unknown_top_level = 1
            [google]
            client_id = "file-id"
            client_secret = "file-secret"
            [sync]
            poll_interval_secs = 99
            [ai]
            enabled = false
            "#,
        )
        .unwrap();
        let env = env_of(&[
            (env::GOOGLE_CLIENT_ID, "env-id"),
            (env::GOOGLE_CLIENT_SECRET, "  "),
            (env::GMAIL_API_BASE, "http://127.0.0.1:9999/"),
            (env::OAUTH_TOKEN_URL, "http://127.0.0.1:9999/token"),
            (env::RODER_PATH, "/opt/roder"),
        ]);
        let c = AppConfig::load_from(Paths::at(dir.path()), env).unwrap();
        assert_eq!(c.google.client_id.as_deref(), Some("env-id"));
        // Blank env values do not override the file.
        assert_eq!(c.google.client_secret.as_deref(), Some("file-secret"));
        assert_eq!(c.google.api_base_url, "http://127.0.0.1:9999");
        assert_eq!(c.google.token_url, "http://127.0.0.1:9999/token");
        assert_eq!(c.google.auth_url, DEFAULT_OAUTH_AUTH_URL);
        assert_eq!(c.sync.poll_interval_secs, 99);
        assert_eq!(c.sync.page_size, SyncConfig::default().page_size);
        assert!(!c.ai.enabled);
        assert_eq!(c.ai.roder_path.as_deref(), Some(Path::new("/opt/roder")));
        assert!(c.google.is_configured());
    }

    #[test]
    fn malformed_file_is_a_config_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), "[google\nclient_id = 3").unwrap();
        let err = AppConfig::load_from(Paths::at(dir.path()), |_| None).unwrap_err();
        assert!(
            matches!(err, Error::Config(ref m) if m.contains("config.toml")),
            "{err}"
        );
    }

    #[test]
    fn save_round_trips_and_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = AppConfig::load_from(Paths::at(dir.path().join("nested")), |_| None).unwrap();
        c.google.client_id = Some("id-1".into());
        c.google.client_secret = Some("secret-1".into());
        c.ui.theme = "dark".into();
        c.ai.model = Some("roder/x/y".into());
        c.save().unwrap();

        let reloaded = AppConfig::load_from(c.paths.clone(), |_| None).unwrap();
        assert_eq!(reloaded, c);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(c.paths.config_file())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn learning_sections_default_on_and_old_configs_load() {
        // Defaults: on, per the user's request.
        let c = AppConfig::default();
        assert!(c.heartbeat.enabled && c.learning.record && c.learning.automate);
        assert_eq!(c.heartbeat.every, "30m");
        assert_eq!(c.heartbeat.active_hours, "07:00-23:00");

        // A config file written before these sections existed loads with
        // the defaults.
        let old = AppConfig::from_toml(
            r#"
            [ai]
            enabled = true
            [notifications]
            dock_badge = false
            "#,
        )
        .unwrap();
        assert_eq!(old.heartbeat, crate::learn::HeartbeatConfig::default());
        assert_eq!(old.learning, crate::learn::LearningConfig::default());

        // Partial sections keep the other defaults and round-trip.
        let mut c = AppConfig::from_toml(
            r#"
            [heartbeat]
            every = "1h"
            [learning]
            automate = false
            "#,
        )
        .unwrap();
        assert_eq!(c.heartbeat.every, "1h");
        assert_eq!(c.heartbeat.active_hours, "07:00-23:00");
        assert!(c.heartbeat.enabled && c.learning.record && !c.learning.automate);
        c.heartbeat.active_hours = "08:30-22:00".into();
        let text = c.to_toml().unwrap();
        assert!(text.contains("[heartbeat]") && text.contains("[learning]"));
        let back = AppConfig::from_toml(&text).unwrap();
        assert_eq!(back.heartbeat, c.heartbeat);
        assert_eq!(back.learning, c.learning);
        assert_eq!(
            Paths::at("/d").memory_dir(),
            std::path::PathBuf::from("/d/memory")
        );
    }

    #[test]
    fn integration_sections_default_load_and_round_trip() {
        use crate::mcp::ActionPolicy;
        use crate::otp::OtpPostAction;

        let c = AppConfig::default();
        assert!(!c.mcp.enabled, "MCP is off until the user enables it");
        assert_eq!(c.mcp.send, ActionPolicy::Ask);
        assert!(c.notifications.enabled && c.otp.enabled && c.notch.enabled);
        assert!(!c.mcp.expose_one_time_codes);

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            r#"
            [mcp]
            enabled = true
            read_only = true
            trash = "deny"
            [notifications]
            dock_badge = false
            [notifications.quiet_hours]
            enabled = true
            start_minute = 60
            [otp]
            post_action = "mark_read"
            auto_clear_secs = 15
            [notch]
            duration_ms = 4000
            "#,
        )
        .unwrap();
        let env = env_of(&[(env::MCP_PORT, "51000")]);
        let mut c = AppConfig::load_from(Paths::at(dir.path()), env).unwrap();
        assert!(c.mcp.enabled && c.mcp.read_only);
        assert_eq!(c.mcp.trash, ActionPolicy::Deny);
        assert_eq!(c.mcp.send, ActionPolicy::Ask);
        assert_eq!(c.mcp.port, 51000);
        assert!(!c.notifications.dock_badge);
        assert!(c.notifications.quiet_hours.enabled);
        assert_eq!(c.notifications.quiet_hours.start_minute, 60);
        assert_eq!(c.notifications.quiet_hours.end_minute, 7 * 60);
        assert_eq!(c.otp.post_action, OtpPostAction::MarkRead);
        assert_eq!(c.otp.auto_clear_secs, 15);
        assert_eq!(c.notch.duration_ms, 4000);

        c.mcp.allowed_origins = vec!["http://localhost:3000".into()];
        c.save().unwrap();
        let reloaded = AppConfig::load_from(c.paths.clone(), |_| None).unwrap();
        assert_eq!(reloaded, c);

        // A bad port in the environment is ignored.
        let c =
            AppConfig::load_from(Paths::at(dir.path()), env_of(&[(env::MCP_PORT, "0")])).unwrap();
        assert_eq!(c.mcp.port, 51000);
        assert_eq!(
            c.paths.widget_snapshot_fallback(),
            dir.path().join("widget-snapshot.json")
        );
    }

    #[test]
    fn sync_policy_keymap_and_snooze_sections_round_trip() {
        let c = AppConfig::default();
        assert_eq!(c.sync.backfill, BackfillPolicy::Months(12));
        assert_eq!(c.sync.imap_pool_size(), 3);
        assert!(c.keymap.is_empty());
        assert_eq!(c.ui.translucency, None);

        let dir = tempfile::tempdir().unwrap();
        // A config file written by the previous release still loads.
        std::fs::write(
            dir.path().join("config.toml"),
            r#"
            [sync]
            poll_interval_secs = 30
            page_size = 50
            initial_sync_max_threads = 5000
            max_concurrency = 4
            undo_send_secs = 10
            "#,
        )
        .unwrap();
        let mut c = AppConfig::load_from(Paths::at(dir.path()), |_| None).unwrap();
        assert_eq!(c.sync.page_size, 50);
        assert_eq!(c.sync.backfill, BackfillPolicy::default());
        assert_eq!(c.sync.polling, PollingPolicy::default());

        c.sync.backfill = BackfillPolicy::Everything;
        c.sync.polling.active_secs = 20;
        c.sync.imap_connections = 99;
        c.snooze.morning_minute = 9 * 60;
        c.ui.translucency = Some(false);
        c.keymap.set("rumomail::Archive", vec!["y".into()]);
        c.keymap.set("rumomail::ToggleImportant", vec![]);
        c.save().unwrap();
        let reloaded = AppConfig::load_from(c.paths.clone(), |_| None).unwrap();
        assert_eq!(reloaded, c);
        assert_eq!(reloaded.sync.imap_pool_size(), 5);
        assert_eq!(
            reloaded.keymap.get("rumomail::Archive"),
            Some(&["y".to_string()][..])
        );
        assert_eq!(
            reloaded.keymap.get("rumomail::ToggleImportant"),
            Some(&[][..])
        );

        c.sync.backfill = BackfillPolicy::Conversations(5_000);
        c.save().unwrap();
        let reloaded = AppConfig::load_from(c.paths.clone(), |_| None).unwrap();
        assert_eq!(reloaded.sync.backfill, BackfillPolicy::Conversations(5_000));
        assert_eq!(c.paths.secrets_file(), dir.path().join("secrets.json"));
    }

    fn keys(keys: &[&str]) -> Vec<String> {
        keys.iter().map(|k| (*k).to_owned()).collect()
    }

    /// `[sidebar]`: empty by default, a config without the section (every
    /// release before it) loads, and the section round-trips.
    #[test]
    fn sidebar_section_defaults_loads_old_configs_and_round_trips() {
        let c = AppConfig::default();
        assert_eq!(c.sidebar, SidebarConfig::default());
        assert!(c.sidebar.order.is_empty() && c.sidebar.hidden.is_empty());

        let old: AppConfig = toml::from_str("[ui]\ntheme = \"dark\"\n").unwrap();
        assert_eq!(old.sidebar, SidebarConfig::default());
        let partial: AppConfig = toml::from_str("[sidebar]\nhidden = [\"spam\"]\n").unwrap();
        assert!(partial.sidebar.order.is_empty());
        assert!(partial.sidebar.is_hidden("spam"));

        let dir = tempfile::tempdir().unwrap();
        let mut c = AppConfig::load_from(Paths::at(dir.path()), |_| None).unwrap();
        c.sidebar.order = keys(&["sent", "inbox", "starred"]);
        c.sidebar.set_hidden("trash", true);
        c.sidebar.set_hidden("account:ada@example.com", true);
        c.save().unwrap();
        let text = std::fs::read_to_string(c.paths.config_file()).unwrap();
        assert!(text.contains("[sidebar]"), "{text}");
        let reloaded = AppConfig::load_from(c.paths.clone(), |_| None).unwrap();
        assert_eq!(reloaded.sidebar, c.sidebar);
        assert_eq!(reloaded, c);
    }

    #[test]
    fn sidebar_hidden_entries_toggle_and_reset() {
        let mut s = SidebarConfig::default();
        assert!(s.set_hidden("inbox", true));
        assert!(!s.set_hidden("inbox", true), "already hidden");
        assert!(s.is_hidden("inbox"));
        assert!(s.set_hidden("inbox", false));
        assert!(!s.is_hidden("inbox"));
        assert!(!s.set_hidden("inbox", false));
        s.order = keys(&["sent"]);
        s.set_hidden("spam", true);
        s.reset();
        assert_eq!(s, SidebarConfig::default());
    }

    /// The saved order wins; unknown keys are dropped; new entries take
    /// their default place, next to the entry they follow by default.
    #[test]
    fn arrange_keeps_the_saved_order_and_places_new_entries() {
        let defaults = ["inbox", "starred", "drafts", "sent", "spam"];
        assert_eq!(arrange(&defaults, &[]), keys(&defaults));
        assert_eq!(
            arrange(
                &defaults,
                &keys(&["sent", "inbox", "starred", "drafts", "spam"])
            ),
            keys(&["sent", "inbox", "starred", "drafts", "spam"])
        );
        // "drafts" is new (not saved): it goes after "starred", as by default.
        assert_eq!(
            arrange(&defaults, &keys(&["starred", "sent", "inbox", "spam"])),
            keys(&["starred", "drafts", "sent", "inbox", "spam"])
        );
        // A new first entry goes first; unknown and repeated keys are dropped.
        assert_eq!(
            arrange(
                &defaults,
                &keys(&["gone", "sent", "starred", "sent", "drafts", "spam"])
            ),
            keys(&["inbox", "sent", "starred", "drafts", "spam"])
        );
    }

    #[test]
    fn moving_skips_hidden_entries_and_stops_at_the_ends() {
        let order = keys(&["inbox", "starred", "drafts", "sent"]);
        let all = |_: &str| true;
        assert_eq!(
            move_by(&order, "starred", -1, all),
            Some(keys(&["starred", "inbox", "drafts", "sent"]))
        );
        assert_eq!(
            move_by(&order, "starred", 1, all),
            Some(keys(&["inbox", "drafts", "starred", "sent"]))
        );
        assert_eq!(move_by(&order, "inbox", -1, all), None, "already first");
        assert_eq!(move_by(&order, "sent", 1, all), None, "already last");
        assert_eq!(move_by(&order, "unknown", 1, all), None);
        // "drafts" is hidden: "sent" moving up lands above "starred"'s
        // neighbour it can see, jumping the hidden entry.
        let shown = |k: &str| k != "drafts";
        assert_eq!(
            move_by(&order, "sent", -1, shown),
            Some(keys(&["inbox", "sent", "starred", "drafts"]))
        );
        assert_eq!(
            move_by(&order, "starred", 1, shown),
            Some(keys(&["inbox", "drafts", "sent", "starred"]))
        );

        // A drop before or after another entry.
        assert_eq!(
            move_to(&order, "sent", "inbox", false),
            Some(keys(&["sent", "inbox", "starred", "drafts"]))
        );
        assert_eq!(
            move_to(&order, "inbox", "drafts", true),
            Some(keys(&["starred", "drafts", "inbox", "sent"]))
        );
        assert_eq!(move_to(&order, "inbox", "inbox", true), None);
        assert_eq!(
            move_to(&order, "inbox", "starred", false),
            None,
            "already there"
        );
    }

    #[test]
    fn debug_output_redacts_the_client_secret() {
        let mut c = AppConfig::default();
        c.google.client_secret = Some("GOCSPX-very-secret".into());
        let dbg = format!("{c:?}");
        assert!(!dbg.contains("very-secret"));
        assert!(dbg.contains("<redacted>"));
    }
}
