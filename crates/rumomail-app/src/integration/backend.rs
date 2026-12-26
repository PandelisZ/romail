//! The composition root: one [`Backend`] holds the real service stack.
//!
//! ```text
//! SqliteStore ── GmailService (sync worker per account, outbox, OAuth)
//!      │               │ ServiceEvent
//!      │               ├──> Mailbox (UI)            state.rs
//!      │               ├──> Pipeline (codes, notifications, notch, widget)
//!      │               └──> McpRuntime (agents; same facade as the UI)
//!      └── RoderEngine (assistant)
//! ```
//!
//! Start-up order is what makes the first paint fast: [`Backend::open`] only
//! opens the database (a millisecond or two) and builds handles, the window
//! then paints from the cache, and [`Backend::start`] (network, sync workers,
//! the MCP listener, demo sign-ins) runs on a background thread afterwards.
//!
//! Demo mode (`rumomail --demo`) is the same stack pointed at an in-process
//! mock Gmail server; see [`Demo`].

use super::SharedConfig;
use super::canvas::{self as canvas_stack, CanvasHandle, DemoCanvas};
use super::channels::{ChannelSorter, DemoSorter};
use super::learning::LearningStack;
use super::mcp::McpRuntime;
use super::pipeline::{Pipeline, PlatformDeps};
use crate::state::Services;
use parking_lot::RwLock;
use rumomail_ai::RoderEngine;
use rumomail_core::ai::{AiEngine, AiRequest, AiStatus, AiStream};
use rumomail_core::backend::TokenStore;
use rumomail_core::config::{AiConfig, AppConfig, Paths};
use rumomail_core::event::{EventBus, ServiceEvent};
use rumomail_core::mcp::{MemorySecretStore, SecretStore};
use rumomail_core::model::{Account, Address};
use rumomail_core::platform::{Clipboard, WidgetWriter};
use rumomail_core::service::MailService;
use rumomail_core::store::MailStore;
use rumomail_core::{Error, Result};
use rumomail_gmail::mock::{IncomingMail, MockGmail, SeedOptions};
use rumomail_gmail::{FileTokenStore, GmailService};
use rumomail_store::SqliteStore;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Environment variable for the demo data-set size (threads per account).
pub const ENV_DEMO_THREADS: &str = "RUMOMAIL_DEMO_THREADS";
/// Threads per demo account when neither the flag nor the variable is set.
pub const DEFAULT_DEMO_THREADS: usize = 300;

// ---------------------------------------------------------------------------
// The assistant, replaceable when its settings change
// ---------------------------------------------------------------------------

/// An [`AiEngine`] whose configuration can be replaced while views hold on
/// to the handle (Settings > Assistant takes effect without a restart).
pub struct SwitchAi {
    engine: RwLock<Arc<RoderEngine>>,
    /// When the last request started (the heartbeat waits while Roder
    /// works for the user).
    last_start: parking_lot::Mutex<Option<Instant>>,
}

impl SwitchAi {
    pub fn new(config: AiConfig) -> Self {
        Self {
            engine: RwLock::new(Arc::new(RoderEngine::new(config))),
            last_start: parking_lot::Mutex::new(None),
        }
    }

    /// Whether a request started in the last `within`.
    pub fn busy_within(&self, within: Duration) -> bool {
        self.last_start
            .lock()
            .is_some_and(|at| at.elapsed() < within)
    }

    pub fn reconfigure(&self, config: &AiConfig) {
        if self.engine.read().config() != config {
            *self.engine.write() = Arc::new(RoderEngine::new(config.clone()));
        }
    }

    fn current(&self) -> Arc<RoderEngine> {
        self.engine.read().clone()
    }
}

impl AiEngine for SwitchAi {
    fn status(&self) -> AiStatus {
        self.current().status()
    }

    fn start(&self, request: AiRequest) -> Result<AiStream> {
        *self.last_start.lock() = Some(Instant::now());
        self.current().start(request)
    }
}

// ---------------------------------------------------------------------------
// Demo mode
// ---------------------------------------------------------------------------

/// One demo mailbox and how it is tagged once signed in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DemoAccount {
    pub email: String,
    pub name: String,
    pub alias: &'static str,
    pub color: &'static str,
}

/// What `--demo` adds on top of the normal launch.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DemoOptions {
    /// Threads per account; `None` = `RUMOMAIL_DEMO_THREADS` or the default.
    pub threads: Option<usize>,
    /// Deliver a sign-in code mail this long after the accounts are ready
    /// (shows the one-time-code flow without a second machine).
    pub code_after: Option<Duration>,
    /// Start without accounts; they come with [`Backend::add_demo_accounts`].
    pub first_run: bool,
}

impl DemoOptions {
    /// Flag, then environment, then the default; clamped to something the
    /// mock server and a laptop handle comfortably.
    pub fn thread_count(&self, env_var: impl Fn(&str) -> Option<String>) -> usize {
        self.threads
            .or_else(|| env_var(ENV_DEMO_THREADS).and_then(|v| v.trim().parse().ok()))
            .unwrap_or(DEFAULT_DEMO_THREADS)
            .clamp(1, 50_000)
    }
}

/// The in-process mock Gmail + OAuth server and its mailboxes. The app talks
/// to it over HTTP exactly as it would to Google: sign-in, sync, send and the
/// outbox all run the production code paths.
pub struct Demo {
    pub mock: MockGmail,
    /// The mock IMAP + SMTP server behind the account that is connected the
    /// default way: e-mail address + app password.
    pub imap: rumomail_imap::mock::MockServer,
    /// Gmail API accounts (signed in through the mock OAuth flow).
    pub accounts: Vec<DemoAccount>,
    /// The IMAP account.
    pub imap_account: DemoAccount,
    threads: usize,
    code_after: Option<Duration>,
    seeded: AtomicBool,
}

/// A mailbox that exists on the mock server but is not signed in, so "Add
/// account" has something to add.
pub const DEMO_SPARE_ACCOUNT: (&str, &str) = ("sam.rivera@example.com", "Sam Rivera");

/// Extra addresses of the demo accounts: a Gmail alias of Personal, one of
/// Work, and an address added by hand to the IMAP account.
pub const DEMO_ALIASES: [&str; 3] = [
    "alex@morgan.studio",
    "sales@northwind.example",
    "hello@sidequest.example",
];

impl Demo {
    /// Bind the server (fast). Mail is generated later, in [`Demo::seed`].
    pub fn start(threads: usize, code_after: Option<Duration>) -> Result<Demo> {
        let mock = MockGmail::start()?;
        let imap_account = DemoAccount {
            email: "alex@sidequest.example".into(),
            name: "Alex Morgan (Sidequest)".into(),
            alias: "Side project",
            color: "#f691b3",
        };
        let imap = rumomail_imap::mock::MockServer::start(rumomail_imap::mock::MockConfig {
            email: imap_account.email.clone(),
            ..rumomail_imap::mock::MockConfig::gmail()
        });
        Ok(Demo {
            mock,
            imap,
            imap_account,
            accounts: vec![
                DemoAccount {
                    email: "alex.morgan@example.com".into(),
                    name: "Alex Morgan".into(),
                    alias: "Personal",
                    color: "#4a86e8",
                },
                DemoAccount {
                    email: "alex@northwind.example".into(),
                    name: "Alex Morgan (Northwind)".into(),
                    alias: "Work",
                    color: "#16a766",
                },
            ],
            threads,
            code_after,
            seeded: AtomicBool::new(false),
        })
    }

    /// Generate the mailboxes. Deterministic per account; idempotent.
    pub fn seed(&self) {
        if self.seeded.swap(true, Ordering::SeqCst) {
            return;
        }
        // The IMAP account is deliberately small.
        self.imap.seed((self.threads / 4).max(1), 0x1ab5);
        for (index, account) in self.accounts.iter().enumerate() {
            let threads = self.threads;
            self.mock.seed_account(
                &account.email,
                &account.name,
                &SeedOptions {
                    seed: 0x5eed + index as u64 * 7919,
                    threads,
                    ..SeedOptions::default()
                },
            );
        }
        // Gmail "Send mail as" addresses (imported on the first sync) and
        // a mail to one of them, so a reply starts from the alias.
        if let [personal, work, ..] = self.accounts.as_slice() {
            self.mock.add_send_as(
                &personal.email,
                DEMO_ALIASES[0],
                "Alex Morgan (Studio)",
                "",
                false,
                false,
            );
            self.mock.add_send_as(
                &work.email,
                DEMO_ALIASES[1],
                "Northwind Sales",
                "team@northwind.example",
                false,
                false,
            );
            self.mock.deliver(
                &personal.email,
                IncomingMail::new(
                    Address::new("Maya Okafor", "maya@okafor-design.example"),
                    "Poster commission for the spring fair",
                    "Hi Alex,\n\nwe loved the studio's work on the autumn programme. Would you \
                     have time for a poster (A2, two colours) for the spring fair? The \
                     deadline would be the end of March.\n\nBest,\nMaya\n",
                )
                .to(Address::new("Morgan Studio", DEMO_ALIASES[0])),
            );
        }
        self.mock.seed_account(
            DEMO_SPARE_ACCOUNT.0,
            DEMO_SPARE_ACCOUNT.1,
            &SeedOptions {
                seed: 0xabcd,
                threads: 40,
                ..SeedOptions::default()
            },
        );
    }

    /// Sign every demo account in through the real OAuth flow, with this
    /// function playing the browser. Accounts already in the store are left
    /// alone. Blocking.
    pub fn sign_in_all(&self, service: &GmailService) -> Result<Vec<Account>> {
        self.seed();
        let store = service.store();
        let mut signed_in = Vec::new();
        for demo in &self.accounts {
            if let Some(existing) = store.find_account_by_email(&demo.email)?
                && existing.authenticated
            {
                signed_in.push(existing);
                continue;
            }
            let mut account = sign_in(service, &self.mock, &demo.email)?;
            account.alias = Some(demo.alias.to_owned());
            account.color = Some(demo.color.to_owned());
            service.update_account(&account)?;
            signed_in.push(account);
        }
        signed_in.push(self.connect_imap(service)?);
        Ok(signed_in)
    }

    /// Connect the IMAP account the way the add-account form does: a live
    /// connection test against the (mock) server, the app password into the
    /// secret store, then the account row. Blocking.
    pub fn connect_imap(&self, service: &GmailService) -> Result<Account> {
        self.seed();
        let demo = &self.imap_account;
        if let Some(existing) = service.store().find_account_by_email(&demo.email)?
            && existing.authenticated
        {
            return Ok(existing);
        }
        let mut request = self.imap.request();
        request.display_name = demo.name.clone();
        let outcome = service.connect_account(0, &request, &rumomail_core::CancelToken::new())?;
        let mut account = match (outcome.account, outcome.report.failure) {
            (Some(account), _) => account,
            (None, Some(failure)) => {
                return Err(failure.into_error(rumomail_core::account::MailProvider::Gmail));
            }
            (None, None) => {
                return Err(Error::Auth(
                    "the demo IMAP account could not be connected".into(),
                ));
            }
        };
        account.alias = Some(demo.alias.to_owned());
        account.color = Some(demo.color.to_owned());
        service.update_account(&account)?;
        // An address added by hand, sent through the account's SMTP server.
        let mut extra = rumomail_core::identity::Identity::manual(
            account.id,
            DEMO_ALIASES[2],
            "Sidequest Games",
        );
        extra.reply_to = Some("support@sidequest.example".into());
        if let Err(error) = service.save_identity(&extra) {
            tracing::warn!(%error, "demo: could not add the IMAP identity");
        }
        Ok(account)
    }

    /// Deliver a sign-in code mail to the first account, as a service would
    /// a moment after the user asked for one.
    pub fn deliver_code_mail(&self) -> (String, String) {
        let code = format!("{:06}", demo_code_number());
        let (head, tail) = code.split_at(3);
        self.mock.deliver(
            &self.accounts[0].email,
            IncomingMail::new(
                Address::new("GitHub", "noreply@github.com"),
                "[GitHub] Your verification code",
                &format!(
                    "Hi Alex,\n\nYour GitHub verification code is {head} {tail}.\n\n\
                     It expires in 10 minutes. If you did not try to sign in, \
                     you can ignore this message.\n\nThanks,\nThe GitHub Team\n"
                ),
            ),
        )
    }

    /// Give the demo something to show for each round-3 feature, through
    /// the same service calls the UI makes: two snoozed conversations, a
    /// message scheduled for tomorrow morning, a send the server refused
    /// (in the Outbox, with Retry), and two Gmail filters. The seeded
    /// newsletters already carry `List-Unsubscribe`. Blocking; waits
    /// (bounded) for the first account's first sync.
    fn seed_features(&self, service: &GmailService) {
        use rumomail_core::Timestamp;
        use rumomail_core::mutation::{MailAction, Mutation};
        use rumomail_core::query::{AccountScope, PageRequest, ThreadQuery};
        use rumomail_core::service::MailService;
        let store = service.store();
        let Some(account) = self
            .accounts
            .first()
            .and_then(|demo| store.find_account_by_email(&demo.email).ok().flatten())
        else {
            return;
        };
        let id = account.id;
        let already = store
            .list_snoozes(AccountScope::One(id))
            .is_ok_and(|snoozes| !snoozes.is_empty());
        if already {
            return;
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline
            && !store
                .sync_state(id)
                .is_ok_and(|state| state.initial_sync_done)
        {
            std::thread::sleep(Duration::from_millis(25));
        }
        let now = Timestamp::now();
        let tomorrow_morning = {
            use chrono::{Duration as Days, Local, TimeZone};
            let day = Local::now().date_naive() + Days::days(1);
            day.and_hms_opt(8, 0, 0)
                .and_then(|time| Local.from_local_datetime(&time).single())
                .map_or(now.plus(Duration::from_secs(86_400)), |time| {
                    Timestamp::from_secs(time.timestamp())
                })
        };
        let step = |what: &str, result: Result<()>| {
            if let Err(error) = result {
                tracing::warn!(%error, "demo: could not seed {what}");
            }
        };

        // Snoozed: the fourth and seventh conversations of the Inbox.
        step(
            "snoozed conversations",
            (|| {
                let inbox = store.list_threads(
                    &ThreadQuery::inbox(AccountScope::One(id)),
                    &PageRequest::top(8),
                )?;
                let threads: Vec<_> = inbox
                    .threads
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| matches!(index, 3 | 6))
                    .map(|(_, thread)| thread.key.clone())
                    .collect();
                if !threads.is_empty() {
                    service.apply(&MailAction::Snooze {
                        threads,
                        wake_at: tomorrow_morning,
                    })?;
                }
                Ok(())
            })(),
        );

        // Scheduled: leaves tomorrow at eight.
        step(
            "a scheduled message",
            (|| {
                let mut draft = service.new_draft(id)?;
                draft.to = vec![rumomail_core::Address::new(
                    "Priya Raman",
                    "priya.raman@northwind.example",
                )];
                draft.subject = "Notes from the planning session".into();
                draft.body = "Hi Priya,\n\nHere are the notes we talked about. \
                    I will send the numbers once finance has signed them off.\n\nAlex\n"
                    .into();
                service.schedule_send(&draft, tomorrow_morning)?;
                Ok(())
            })(),
        );

        // A send the server refused: listed in the Outbox with its reason;
        // Retry sends it (the mock accepts it).
        step(
            "a failed outbox entry",
            (|| {
                let mut draft = service.new_draft(id)?;
                draft.to = vec![rumomail_core::Address::new(
                    "Jonas Weber",
                    "jonas.weber@halden.example",
                )];
                draft.subject = "Contract draft, second round".into();
                draft.body = "Jonas,\n\nthe marked-up contract is attached to the shared \
                    folder. Two open points on page four.\n\nAlex\n"
                    .into();
                service.save_draft(&draft)?;
                let queued = store.apply_local_mutation(
                    id,
                    &Mutation::SendScheduled {
                        draft_id: draft.id.clone(),
                        send_at: now.plus(Duration::from_secs(3600)),
                    },
                    now.plus(Duration::from_secs(3600)),
                )?;
                store.fail_mutation(
                    queued.mutation_id,
                    "The server refused the message (552: mailbox quota of the recipient exceeded).",
                )?;
                Ok(())
            })(),
        );

        // Filters, as made in Gmail's own settings; Settings lists them.
        if store
            .list_filters(id)
            .is_ok_and(|filters| filters.is_empty())
        {
            let receipts = self.mock.label_named(&account.email, "Receipts");
            if let Some(label) = receipts {
                self.mock.create_filter(
                    &account.email,
                    serde_json::json!({
                        "criteria": {"subject": "receipt OR invoice"},
                        "action": {"addLabelIds": [label.id]}
                    }),
                );
            }
            self.mock.create_filter(
                &account.email,
                serde_json::json!({
                    "criteria": {"from": "newsletter@dispatch.example"},
                    "action": {"removeLabelIds": ["INBOX"]}
                }),
            );
            step("filters", service.refresh_mail_settings(id));
        }
    }

    fn run_extras(&self) {
        if let Some(delay) = self.code_after {
            std::thread::sleep(delay);
            self.deliver_code_mail();
        }
    }
}

/// A different code each time, without pulling in a random-number crate.
fn demo_code_number() -> u32 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos());
    100_000 + nanos % 900_000
}

/// Run one sign-in against the mock server: start the flow, approve it as
/// `email` would in the browser, wait for the service to finish.
pub fn sign_in(service: &GmailService, mock: &MockGmail, email: &str) -> Result<Account> {
    let events = service.subscribe();
    let flow = service.begin_add_account()?;
    mock.approve(&flow.authorize_url, email)?;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match events.try_recv() {
            Ok(ServiceEvent::AccountAdded { flow_id, account }) if flow_id == flow.flow_id => {
                return Ok(account);
            }
            Ok(ServiceEvent::AuthFailed { flow_id, message }) if flow_id == flow.flow_id => {
                return Err(Error::Auth(message));
            }
            Ok(_) => {}
            Err(_) if Instant::now() >= deadline => {
                service.cancel_add_account(flow.flow_id);
                return Err(Error::Auth("the demo sign-in timed out".into()));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(5)),
        }
    }
}

// ---------------------------------------------------------------------------
// Backend
// ---------------------------------------------------------------------------

/// Everything outside the service stack that a [`Backend`] is built from.
/// The app uses [`BackendParts::native`]; tests pass fakes and temp paths.
pub struct BackendParts {
    pub tokens: Arc<dyn TokenStore>,
    /// The MCP token and IMAP app passwords use the system credential store
    /// in the app and a memory store in demo mode.
    pub secrets: Arc<dyn SecretStore>,
    /// Which certificate authorities IMAP / SMTP connections trust. Always
    /// the public roots in the app; demo mode and tests add the mock
    /// server's throw-away CA. Verification is never off.
    pub imap_trust: rumomail_imap::TrustRoots,
    pub platform: PlatformDeps,
}

impl BackendParts {
    /// The real macOS services. Must be called on the main thread before the
    /// application finishes launching (the notification delegate has to
    /// exist by then to receive the click that launched the app).
    pub fn native(config: &AppConfig) -> BackendParts {
        let events = Arc::new(EventBus::new());
        let notifier = Arc::new(rumomail_platform::notifications::UserNotifier::new(
            events.clone(),
        ));
        Self::native_with(config, events, notifier)
    }

    /// Build the real platform services from an already-created event bus and
    /// notifier (so `UserNotifier` can be installed on the main thread while
    /// the rest of [`Backend::open`] runs on a background thread in parallel
    /// with GPUI startup).
    pub fn native_with(
        config: &AppConfig,
        events: Arc<EventBus<rumomail_core::platform::PlatformEvent>>,
        notifier: Arc<dyn rumomail_core::platform::Notifier>,
    ) -> BackendParts {
        use rumomail_platform::clipboard::Pasteboard;
        use rumomail_platform::notch::NotchPanel;
        use rumomail_platform::otp::Extractor;

        let clipboard: Arc<dyn Clipboard> = Arc::new(Pasteboard::general());
        let notch = NotchPanel::new(events.clone()).with_clipboard(clipboard.clone());

        // Demo data never reaches the real Keychain or the real widget: the
        // widget's snapshot path is fixed, so only the instance that owns the
        // default data directory may write it.
        let owns_default_dir = Paths::default_location()
            .map(|paths| paths.data_dir == config.paths.data_dir)
            .unwrap_or(false);
        let owns_default_demo_dir = Paths::default_location()
            .map(|paths| paths.demo().data_dir == config.paths.data_dir)
            .unwrap_or(false);
        let widget: Option<Arc<dyn WidgetWriter>> = if config.demo {
            // Sample data may fill the widget only where no real snapshot
            // exists (`for_demo` never overwrites a real account's), and
            // only for a plain `--demo`, not an automation run with its own
            // data directory.
            if owns_default_demo_dir {
                rumomail_platform::widget::SnapshotWriter::for_demo()
                    .ok()
                    .flatten()
                    .map(|writer| Arc::new(writer) as Arc<dyn WidgetWriter>)
            } else {
                None
            }
        } else if !owns_default_dir {
            None
        } else {
            rumomail_platform::widget::SnapshotWriter::for_current_bundle()
                .ok()
                .map(|writer| Arc::new(writer) as Arc<dyn WidgetWriter>)
        };
        let (tokens, secrets): (Arc<dyn TokenStore>, Arc<dyn SecretStore>) = if config.demo {
            (
                Arc::new(FileTokenStore::new(config.paths.tokens_file())),
                Arc::new(MemorySecretStore::default()),
            )
        } else {
            #[cfg(windows)]
            {
                let credentials = Arc::new(rumomail_platform::credentials::WindowsCredentialStore);
                (credentials.clone(), credentials)
            }
            #[cfg(not(windows))]
            (
                rumomail_gmail::default_token_store(&config.paths),
                // Scoped to the data directory: only the user's own folder
                // reaches the existing app passwords and MCP token, so a
                // signed RumoMail started on a folder someone else prepared
                // (`--data-dir`) cannot read them.
                Arc::new(rumomail_platform::keychain::KeychainSecretStore::for_paths(
                    &config.paths,
                )),
            )
        };
        BackendParts {
            tokens,
            secrets,
            imap_trust: rumomail_imap::TrustRoots::Public,
            platform: PlatformDeps {
                scanner: Arc::new(Extractor::new()),
                clipboard,
                notch: Arc::new(notch),
                notifier,
                widget,
                // Once per process; a second backend in the same process
                // (never in the app) simply has no signal guard.
                #[cfg(unix)]
                termination: rumomail_platform::signals::install(events.clone()).ok(),
                events,
            },
        }
    }
}

/// Where the IMAP backend keeps its UID index (ids only; no mail, no
/// credentials).
pub fn imap_state_dir(paths: &Paths) -> std::path::PathBuf {
    paths.data_dir.join("imap")
}

/// The canvas, handed over once [`Backend::start`] has opened it.
type CanvasReady = (
    async_channel::Sender<Arc<dyn rumomail_canvas::Canvas>>,
    async_channel::Receiver<Arc<dyn rumomail_canvas::Canvas>>,
);

pub struct Backend {
    pub store: Arc<SqliteStore>,
    pub service: GmailService,
    pub ai: Arc<SwitchAi>,
    pub config: SharedConfig,
    pub pipeline: Arc<Pipeline>,
    pub mcp: Arc<McpRuntime>,
    /// The activity log, the heartbeat and what it learned.
    pub learning: Arc<LearningStack>,
    /// Sorts new mail into channels.
    pub channels: Arc<ChannelSorter>,
    /// The rumomail.com account (`None` in the demo).
    pub cloud: Option<Arc<rumomail_cloud::worker::Worker>>,
    /// The account's sync asking for the settings, answered on the UI thread.
    pub cloud_settings: async_channel::Receiver<super::cloud::Request>,
    pub demo: Option<Arc<Demo>>,
    /// Which canvas `--demo` shows (ignored outside the demo).
    pub demo_canvas: DemoCanvas,
    /// The canvas, once [`Backend::start`] has opened it.
    canvas: parking_lot::Mutex<Option<CanvasHandle>>,
    /// Hands the opened canvas to the UI (one message).
    canvas_ready: CanvasReady,
    scanner: Arc<dyn rumomail_core::otp::OneTimeCodeScanner>,
    /// The token and secret stores, for [`Backend::read_secrets_once`]
    /// (`None` in the demo, which never reaches the Keychain).
    secret_stores: Option<(Arc<dyn TokenStore>, Arc<dyn SecretStore>)>,
    started: AtomicBool,
    ready: AtomicBool,
    /// A demo's first run waits here for its accounts.
    first_run: parking_lot::Mutex<Option<FirstRun>>,
}

type FirstRun = (
    std::sync::mpsc::Sender<()>,
    Option<std::sync::mpsc::Receiver<()>>,
);

impl Backend {
    /// Open the database and build every handle. No network, no threads:
    /// cheap enough to run before the window opens.
    pub fn open(config: AppConfig, parts: BackendParts) -> Result<Backend> {
        Self::open_with_demo(config, parts, None)
    }

    /// A demo backend: starts the mock server, points the configuration at
    /// it and starts from an empty cache (the mock's mailboxes live in
    /// memory, so a cache from an earlier run would describe mail that no
    /// longer exists).
    pub fn open_demo(
        mut config: AppConfig,
        options: &DemoOptions,
        parts: impl FnOnce(&AppConfig) -> BackendParts,
    ) -> Result<Backend> {
        config.demo = true;
        config.channels.enabled = !options.first_run;
        config.channels.read_text = true;
        let threads = options.thread_count(rumomail_core::config::env::var);
        let demo = Demo::start(threads, options.code_after)?;
        demo.mock.configure(&mut config);
        config.sync.poll_interval_secs = config.sync.poll_interval_secs.min(5);
        // The worker paces itself from the polling policy; keep the demo lively.
        config.sync.polling.idle_secs = config.sync.polling.idle_secs.min(5);
        config.sync.polling.max_idle_secs = config.sync.polling.max_idle_secs.min(5);
        config.paths.ensure()?;
        for file in ["romail.db", "romail.db-wal", "romail.db-shm", "tokens.json"] {
            let _ = std::fs::remove_file(config.paths.data_dir.join(file));
        }
        let _ = std::fs::remove_dir_all(config.paths.attachments_dir());
        let _ = std::fs::remove_dir_all(imap_state_dir(&config.paths));
        // What the demo learned last time described mail that is gone.
        let _ = std::fs::remove_dir_all(config.paths.memory_dir());
        let mut parts = parts(&config);
        parts.imap_trust = demo.imap.trust();
        let backend = Self::open_with_demo(config, parts, Some(Arc::new(demo)))?;
        if options.first_run {
            let (accounts, waiting) = std::sync::mpsc::channel();
            *backend.first_run.lock() = Some((accounts, Some(waiting)));
        }
        Ok(backend)
    }

    fn open_with_demo(
        config: AppConfig,
        parts: BackendParts,
        demo: Option<Arc<Demo>>,
    ) -> Result<Backend> {
        config.paths.ensure()?;
        let store = Arc::new(SqliteStore::open(config.paths.database_file())?);
        // When the startup thread is about to prefetch on this same thread,
        // skip spawning a competing warm-reader thread (which would open a
        // duplicate reader connection).
        if !crate::startup::launching() {
            let warm = store.clone();
            let _ = std::thread::Builder::new()
                .name("rumomail-db-warm".into())
                .spawn(move || {
                    let _ = warm.warm_reader();
                });
        }
        let store_dyn: Arc<dyn MailStore> = store.clone();
        // The same store instances the engine uses: a refusal remembered
        // while reading them up front applies to the engine's reads too.
        let secret_stores =
            (demo.is_none() && !config.demo).then(|| (parts.tokens.clone(), parts.secrets.clone()));
        let service = GmailService::new(store_dyn, config.clone(), parts.tokens);
        // IMAP + SMTP accounts (the default connection kind) run on the same
        // engine through this provider; XOAUTH2 accounts borrow the Gmail
        // crate's OAuth tokens.
        let imap = rumomail_imap::ImapProvider::new(parts.secrets.clone(), config.sync.clone())
            .with_oauth(service.access_token_source())
            .with_trust_roots(parts.imap_trust)
            .with_state_dir(imap_state_dir(&config.paths));
        let service = service.with_provider(Arc::new(imap));
        let service_dyn: Arc<dyn MailService> = Arc::new(service.clone());
        let ai = Arc::new(SwitchAi::new(config.ai.clone()));
        let demo_mode = demo.is_some() || config.demo;
        let shared: SharedConfig = Arc::new(RwLock::new(config));
        let scanner = parts.platform.scanner.clone();
        let pipeline = Arc::new(Pipeline::new(
            parts.platform,
            service_dyn.clone(),
            shared.clone(),
        ));
        let busy_ai = ai.clone();
        let learning = Arc::new(LearningStack::new(
            store.clone(),
            store.clone(),
            service_dyn.clone(),
            Some(scanner.clone()),
            shared.clone(),
            // The demo never asks the real Roder in the background.
            (!demo_mode).then(|| ai.clone() as Arc<dyn AiEngine>),
            Arc::new(move || busy_ai.busy_within(Duration::from_secs(60))),
        ));
        pipeline.set_learning(learning.clone());
        let channels = Arc::new(ChannelSorter::new(
            store.clone(),
            service_dyn.clone(),
            scanner.clone(),
            if demo_mode {
                Arc::new(DemoSorter)
            } else {
                ai.clone()
            },
            shared.clone(),
        ));
        let mcp = Arc::new(McpRuntime::new(
            service_dyn,
            shared.clone(),
            parts.secrets,
            scanner.clone(),
        ));
        mcp.set_activity_sink(Some(learning.sink()));
        let (settings, cloud_settings) = super::cloud::UiSettings::new();
        let cloud = secret_stores.as_ref().map(|(_, secrets)| {
            use rumomail_cloud::client::{Client, ENV_ORIGIN, origin};
            let wanted = rumomail_core::config::env::var(ENV_ORIGIN);
            Arc::new(rumomail_cloud::worker::Worker::new(
                rumomail_cloud::device::Device {
                    store: store.clone(),
                    service: Arc::new(service.clone()),
                    secrets: secrets.clone(),
                    settings: Arc::new(settings),
                    config: shared.read().paths.config_file(),
                    themes: shared.read().paths.themes_dir(),
                },
                Client::new(origin(wanted.as_deref()), secrets.clone()),
            ))
        });
        Ok(Backend {
            store,
            service,
            ai,
            config: shared,
            pipeline,
            mcp,
            learning,
            channels,
            cloud,
            cloud_settings,
            demo,
            demo_canvas: DemoCanvas::default(),
            canvas: parking_lot::Mutex::new(None),
            canvas_ready: async_channel::bounded(1),
            scanner,
            secret_stores,
            started: AtomicBool::new(false),
            ready: AtomicBool::new(false),
            first_run: parking_lot::Mutex::new(None),
        })
    }

    /// The handles the UI is built on.
    pub fn services(&self) -> Services {
        Services {
            store: self.store.clone(),
            service: Arc::new(self.service.clone()),
            ai: self.ai.clone(),
            config: self.config.read().clone(),
        }
    }

    pub fn config(&self) -> AppConfig {
        self.config.read().clone()
    }

    /// Everything that needs threads or the network: the platform pipeline,
    /// the sync workers, the MCP listener and (demo) the sign-ins. Blocking;
    /// call from a background thread once the window is up. Idempotent.
    pub fn start(&self) -> Result<()> {
        if self.started.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.learning.reload_rules();
        rumomail_platform::otp::Extractor::warm();
        self.read_secrets_once();
        self.pipeline
            .spawn()
            .map_err(|e| Error::Internal(format!("cannot start the platform thread: {e}")))?;
        self.service.start()?;
        self.channels
            .spawn()
            .map_err(|e| Error::Internal(format!("cannot start the channel sorter: {e}")))?;
        if let Some(cloud) = &self.cloud {
            cloud
                .spawn()
                .map_err(|e| Error::Internal(format!("cannot start the account sync: {e}")))?;
        }
        // The listener first: the canvas agent's endpoint has to be known
        // before the engine's schedule can start a briefing.
        self.mcp.apply();
        if let Some(demo) = &self.demo {
            let waiting = self.first_run.lock().as_mut().and_then(|it| it.1.take());
            if let Some(waiting) = waiting {
                let _ = waiting.recv();
            }
            demo.sign_in_all(&self.service)?;
            self.link_demo_shared_labels();
            demo.seed_features(&self.service);
            self.ready.store(true, Ordering::SeqCst);
            self.pipeline.request_notification_permission();
            // A briefing needs the demo mail, which the first sync brings.
            self.wait_settled(Duration::from_secs(30));
            self.learning.seed_demo();
            self.open_canvas();
            demo.run_extras();
        } else {
            self.open_canvas();
            // After the update from Romail 0.2.x: MCP clients that start
            // Romail's bridge, and the default mail app. Once; file and
            // Launch Services work, so on its own thread.
            let _ = std::thread::Builder::new()
                .name("rumomail-migrate".into())
                .spawn(|| {
                    rumomail_platform::migrate::update_agent_configs_once(
                        rumomail_core::platform::BUNDLE_ID,
                    );
                    rumomail_platform::migrate::restore_default_mail_app();
                });
        }
        self.ready.store(true, Ordering::SeqCst);
        self.pipeline.request_notification_permission();
        Ok(())
    }

    /// Read every secret this launch will need (each account's sign-in or
    /// app password, the MCP token) once, one after another, before the
    /// sync workers start.
    ///
    /// After the update from Romail 0.2.x the secrets are still Romail's
    /// Keychain items, and macOS asks once per item whether RumoMail may
    /// use them (see `rumomail_core::keychain`). Reading them here puts
    /// those questions together, right at launch, instead of at random
    /// moments of the first sync; each answer is final for the launch (an
    /// allowed item is copied to RumoMail's own, a refused one is reported
    /// on its account as "enter it again"). Once copied, this is a few
    /// Keychain reads without any question.
    fn read_secrets_once(&self) {
        let Some((tokens, secrets)) = &self.secret_stores else {
            return;
        };
        let accounts = match self.store.list_accounts() {
            Ok(accounts) => accounts,
            Err(error) => {
                tracing::warn!(%error, "keychain: could not list the accounts");
                return;
            }
        };
        self.load_ai_key(&self.config().ai);
        let mut read = 0usize;
        let mut refused = 0usize;
        let mut note = |result: Result<bool>| match result {
            Ok(_) => read += 1,
            Err(error) if error.needs_reauth() => refused += 1,
            Err(error) => tracing::warn!(%error, "keychain: a secret could not be read"),
        };
        for account in &accounts {
            use rumomail_core::account::AuthMethod;
            let password = account
                .connection
                .settings()
                .is_some_and(|settings| settings.auth == AuthMethod::Password);
            if password {
                let name = rumomail_core::account::password_secret_name(&account.email);
                note(secrets.get(&name).map(|v| v.is_some()));
            } else {
                note(tokens.load(&account.email).map(|v| v.is_some()));
            }
        }
        if self.config().mcp.enabled {
            note(
                secrets
                    .get(rumomail_core::mcp::MCP_TOKEN_SECRET)
                    .map(|v| v.is_some()),
            );
        }
        tracing::info!(read, refused, "keychain: secrets read at launch");
    }

    /// The API key of the AI chosen in `config`, if it uses one.
    fn load_ai_key(&self, config: &AiConfig) {
        if let Some((_, secrets)) = &self.secret_stores
            && let Err(error) = rumomail_ai::connect::load_key(config, secrets.as_ref())
        {
            tracing::warn!(%error, "keychain: the AI key could not be read");
        }
    }

    /// The accounts of a demo that started without them. `false` anywhere
    /// else, and once they were asked for.
    pub fn add_demo_accounts(&self) -> bool {
        self.first_run
            .lock()
            .take()
            .is_some_and(|(accounts, _)| accounts.send(()).is_ok())
    }

    /// What the "connect your AI" screens use.
    pub fn connect(&self) -> Arc<dyn super::connect::Connect> {
        match &self.secret_stores {
            Some((_, secrets)) => Arc::new(super::connect::Native {
                secrets: secrets.clone(),
            }),
            None => Arc::new(super::connect::Scripted::demo()),
        }
    }

    /// The rumomail.com account, or in the demo something that acts like it.
    pub fn account(&self) -> Arc<dyn rumomail_cloud::worker::Cloud> {
        match &self.cloud {
            Some(cloud) => cloud.clone(),
            None => Arc::new(super::cloud::Scripted::demo()),
        }
    }

    fn wait_settled(&self, limit: Duration) {
        let deadline = Instant::now() + limit;
        while !self.is_settled() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Open the canvas (when `[canvas] enabled`) and hand it to the MCP
    /// listener and to the UI. Blocking; part of [`Backend::start`].
    fn open_canvas(&self) {
        let config = self.config();
        if !config.canvas.enabled || self.canvas.lock().is_some() {
            return;
        }
        let scripted = self.demo.is_some()
            && (self.demo_canvas == DemoCanvas::Scripted || !canvas_stack::agent_ready(&config));
        let handle = if scripted {
            CanvasHandle::Scripted(canvas_stack::scripted_demo(
                self.store.clone(),
                Some(Arc::new(self.service.clone())),
            ))
        } else {
            match canvas_stack::open_engine(
                &config,
                Arc::new(self.service.clone()),
                Some(self.scanner.clone()),
                self.mcp.local_url(),
            ) {
                Ok(engine) => {
                    // Briefings and asks know what RumoMail learned.
                    let learning = self.learning.clone();
                    engine.set_personal_context(Arc::new(move || learning.profile()));
                    CanvasHandle::Engine(engine)
                }
                Err(error) => {
                    tracing::error!(%error, "canvas: the engine could not open");
                    return;
                }
            }
        };
        let canvas = handle.canvas();
        self.mcp.set_canvas(Some(canvas.clone()));
        *self.canvas.lock() = Some(handle);
        let _ = self.canvas_ready.0.try_send(canvas);
    }

    /// The canvas, once open.
    pub fn canvas(&self) -> Option<CanvasHandle> {
        self.canvas.lock().clone()
    }

    /// Resolves with the canvas once [`Backend::start`] has opened it
    /// (never, when the Canvas is off or the engine failed to open).
    pub fn canvas_ready(&self) -> async_channel::Receiver<Arc<dyn rumomail_canvas::Canvas>> {
        self.canvas_ready.1.clone()
    }

    /// Demo only: once every account has its labels, merge the labels that
    /// exist under the same name in several accounts ("Travel", "Receipts")
    /// into shared labels, the way a user would accept the suggestions in
    /// Settings → Labels.
    fn link_demo_shared_labels(&self) {
        use rumomail_core::service::MailService;
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            let accounts = self.store.list_accounts().unwrap_or_default();
            let labelled = accounts.iter().all(|account| {
                self.store
                    .list_labels(account.id)
                    .is_ok_and(|labels| !labels.is_empty())
            });
            if labelled {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let suggestions = match self.service.shared_label_suggestions() {
            Ok(suggestions) => suggestions,
            Err(error) => {
                tracing::warn!(%error, "demo: no shared-label suggestions");
                return;
            }
        };
        for suggestion in suggestions.iter().filter(|s| s.existing.is_none()).take(2) {
            if let Err(error) = self.service.accept_shared_label_suggestion(suggestion) {
                tracing::warn!(%error, "demo: could not create a shared label");
            }
        }
    }

    /// Whether [`Backend::start`] has finished its start-up work and no
    /// account is in the middle of its first download. Automation
    /// (`--keys`, `--screenshot`) waits for this so it acts on a full list.
    pub fn is_settled(&self) -> bool {
        // A first run has nothing to wait for but the user.
        if self.first_run.lock().is_some() {
            return true;
        }
        use rumomail_core::SyncPhase;
        if !self.ready.load(Ordering::SeqCst) {
            return false;
        }
        let Ok(accounts) = self.store.list_accounts() else {
            return false;
        };
        accounts.iter().all(|account| {
            let synced = self
                .store
                .sync_state(account.id)
                .is_ok_and(|state| state.initial_sync_done);
            let phase = self.service.sync_status(account.id).phase;
            !account.authenticated
                || (synced && matches!(phase, SyncPhase::Idle | SyncPhase::Outbox))
        })
    }

    /// Apply a configuration change from Settings or onboarding to every
    /// running part. Blocking (may restart workers and rebind the MCP port).
    pub fn reconfigure(&self, config: &AppConfig) {
        {
            let mut current = self.config.write();
            let paths = current.paths.clone();
            let demo = current.demo;
            *current = config.clone();
            current.paths = paths;
            current.demo = demo;
        }
        self.service.reconfigure(config);
        self.load_ai_key(&config.ai);
        self.ai.reconfigure(&config.ai);
        self.learning.reconfigure();
        self.channels.retry();
        if let Some(cloud) = &self.cloud {
            rumomail_cloud::worker::Cloud::changed(cloud.as_ref());
        }
        let canvas = self.canvas();
        if let Some(engine) = canvas.as_ref().and_then(CanvasHandle::engine)
            && let Err(error) =
                rumomail_canvas::Canvas::set_config(engine.as_ref(), config.canvas.clone())
        {
            tracing::warn!(%error, "canvas: settings not applied");
        }
        if self.started.load(Ordering::SeqCst) {
            self.mcp.apply();
            if let Some(engine) = canvas.as_ref().and_then(CanvasHandle::engine) {
                engine.set_mcp_endpoint(canvas_stack::endpoint(self.mcp.local_url()));
            }
        }
    }

    pub fn shutdown(&self) {
        if let Some(canvas) = self.canvas() {
            canvas.canvas().shutdown();
        }
        self.mcp.stop();
        self.pipeline.stop();
        self.channels.stop();
        if let Some(cloud) = &self.cloud {
            cloud.stop();
        }
        self.service.shutdown();
        if let Some(demo) = &self.demo {
            demo.mock.shutdown();
        }
        // The IMAP mock stops when the `Demo` is dropped.
    }
}
