//! Syncing in the background.
//!
//! One thread syncs at launch, a moment after something changed here, every
//! two minutes, and when the user comes back to the app. While signed out it
//! sleeps and nothing is sent anywhere.

use crate::client::{Client, Me};
use crate::device::Device;
use crate::engine::{Collection, Local as _, Remote, State, has_edits, has_pending, sync};
use parking_lot::Mutex;
use rumomail_core::event::{EventBus, ServiceEvent};
use rumomail_core::time::Timestamp;
use rumomail_core::{CancelToken, Error, Result, async_channel};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

/// How often the account is asked for news.
const EVERY: Duration = Duration::from_secs(120);
/// Changes made within this long of each other go together.
const SETTLE: Duration = Duration::from_secs(2);
const SETTLE_AT_MOST: Duration = Duration::from_secs(10);
/// Coming back to the app asks for news unless it was asked this recently.
const FRESH: Duration = Duration::from_secs(15);
const FIRST_RETRY: Duration = Duration::from_secs(30);
const LAST_RETRY: Duration = Duration::from_secs(30 * 60);
/// The setting that says who is signed in.
const USER: &str = "cloud.user";

/// Where the account stands, for Settings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    /// Who is signed in.
    pub email: Option<String>,
    pub syncing: bool,
    /// The last sync that worked, since the app started.
    pub synced_at: Option<Timestamp>,
    /// Why the last one did not.
    pub problem: Option<String>,
    /// The server no longer knows this computer.
    pub sign_in_again: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CloudEvent {
    /// [`Cloud::status`] changed.
    Status,
    /// Mail accounts came from another computer; they need their password.
    Accounts(Vec<String>),
}

/// The account, as the app uses it.
pub trait Cloud: Send + Sync {
    fn status(&self) -> Status;
    fn subscribe(&self) -> async_channel::Receiver<CloudEvent>;
    /// Sign in with the browser, which `open` opens. Blocking. Returns who.
    fn sign_in(&self, open: &dyn Fn(&str), cancel: &CancelToken) -> Result<String>;
    /// Blocking. Everything stays on this computer.
    fn sign_out(&self) -> Result<()>;
    /// Sync now.
    fn sync_now(&self);
    /// The user came back to the app.
    fn look(&self);
    /// Something that syncs may have changed.
    fn changed(&self);
    /// The page for devices and synced data.
    fn account_url(&self) -> String;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wake {
    Changed,
    Look,
    Now,
}

/// What a change here calls for.
enum ToDo {
    Send,
    /// Nothing to send, but something received is waiting.
    Retry,
    Nothing,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct User {
    id: String,
    email: String,
}

pub struct Worker {
    device: Device,
    client: Client,
    status: Mutex<Status>,
    /// Held while syncing, so that nobody signs in or out meanwhile.
    session: Mutex<Option<State>>,
    /// The browser is out signing in: the tokens may be somebody else's.
    signing_in: AtomicBool,
    events: EventBus<CloudEvent>,
    wake: Mutex<Option<mpsc::Sender<Wake>>>,
    stop: AtomicBool,
}

impl Worker {
    pub fn new(device: Device, client: Client) -> Self {
        Self {
            device,
            client,
            status: Mutex::default(),
            session: Mutex::default(),
            signing_in: AtomicBool::new(false),
            events: EventBus::new(),
            wake: Mutex::new(None),
            stop: AtomicBool::new(false),
        }
    }

    /// Run on threads of its own until [`Self::stop`].
    pub fn spawn(self: &Arc<Self>) -> std::io::Result<()> {
        let (tx, rx) = mpsc::channel();
        *self.wake.lock() = Some(tx.clone());
        let events = self.device.service.subscribe();
        std::thread::Builder::new()
            .name("rumomail-account-events".into())
            .spawn(move || {
                while let Ok(event) = events.recv_blocking() {
                    let relevant = matches!(
                        event,
                        ServiceEvent::AccountsChanged
                            | ServiceEvent::AccountAdded { .. }
                            | ServiceEvent::LabelsChanged { .. }
                            | ServiceEvent::LabelEdited { .. }
                            | ServiceEvent::SharedLabelsChanged { .. }
                            | ServiceEvent::ChannelsChanged
                    );
                    if relevant && tx.send(Wake::Changed).is_err() {
                        break;
                    }
                }
            })?;
        let this = self.clone();
        std::thread::Builder::new()
            .name("rumomail-account".into())
            .spawn(move || this.run(&rx))?;
        Ok(())
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.send(Wake::Now);
        *self.wake.lock() = None;
    }

    fn send(&self, wake: Wake) {
        if let Some(tx) = self.wake.lock().as_ref() {
            let _ = tx.send(wake);
        }
    }

    fn set_status(&self, change: impl FnOnce(&mut Status)) {
        {
            let mut status = self.status.lock();
            let before = status.clone();
            change(&mut status);
            if *status == before {
                return;
            }
        }
        self.events.publish(CloudEvent::Status);
    }

    fn user(&self) -> Result<Option<User>> {
        let saved = self.device.store.get_setting(USER)?;
        Ok(saved.and_then(|json| serde_json::from_str(&json).ok()))
    }

    fn run(&self, rx: &mpsc::Receiver<Wake>) {
        match self.user() {
            Ok(user) => self.set_status(|s| s.email = user.map(|u| u.email)),
            Err(error) => tracing::warn!(%error, "account sync: could not read who is signed in"),
        }
        let mut due = Instant::now();
        let mut last_try: Option<Instant> = None;
        let mut failures = 0u32;
        loop {
            let status = self.status();
            let idle = status.email.is_none() || status.sign_in_again;
            let wake = if idle {
                rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
            } else {
                rx.recv_timeout(due.saturating_duration_since(Instant::now()))
            };
            if self.stop.load(Ordering::SeqCst) {
                return;
            }
            let status = self.status();
            let idle = status.email.is_none() || status.sign_in_again;
            match wake {
                Err(RecvTimeoutError::Disconnected) => return,
                Ok(wake) if idle && wake != Wake::Now => continue,
                Ok(Wake::Changed) => {
                    let now = self.settle(rx);
                    // After a failure an edit waits for the next try.
                    if !now && failures > 0 {
                        continue;
                    }
                    let to_do = if now { ToDo::Send } else { self.to_do() };
                    match to_do {
                        ToDo::Send => {}
                        // What an item waits for may be here, but this must
                        // not run as fast as things change.
                        ToDo::Retry => {
                            let next = last_try.map_or_else(Instant::now, |at| at + FRESH);
                            if next > Instant::now() {
                                due = due.min(next);
                                continue;
                            }
                        }
                        ToDo::Nothing => continue,
                    }
                }
                Ok(Wake::Look) if last_try.is_some_and(|at| at.elapsed() < FRESH) => continue,
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
            }
            if self.stop.load(Ordering::SeqCst) {
                return;
            }
            last_try = Some(Instant::now());
            due = Instant::now()
                + match self.sync_once() {
                    Ok(()) => {
                        failures = 0;
                        EVERY
                    }
                    Err(error) => {
                        tracing::info!(%error, "account sync: will try again");
                        failures += 1;
                        FIRST_RETRY
                            .saturating_mul(1 << failures.saturating_sub(1).min(10))
                            .min(LAST_RETRY)
                    }
                };
        }
    }

    /// Wait until changes stop coming. True if a sync was asked for.
    fn settle(&self, rx: &mpsc::Receiver<Wake>) -> bool {
        let end = Instant::now() + SETTLE_AT_MOST;
        while Instant::now() < end {
            match rx.recv_timeout(SETTLE) {
                Ok(Wake::Now) => return true,
                Ok(_) => {}
                Err(_) => break,
            }
        }
        false
    }

    /// Compares only; most changes in the mail are nothing to the account.
    fn to_do(&self) -> ToDo {
        let mut session = self.session.lock();
        let result = self.state(&mut session).and_then(|state| {
            Ok(if has_edits(state, &self.device.snapshot()?) {
                ToDo::Send
            } else if has_pending(state) {
                ToDo::Retry
            } else {
                ToDo::Nothing
            })
        });
        result.unwrap_or(ToDo::Send)
    }

    fn state<'a>(&self, session: &'a mut Option<State>) -> Result<&'a mut State> {
        if session.is_none() {
            // Unreadable: meet the account like a new computer would.
            let mut state = State::from_rows(self.device.store.cloud_rows()?).unwrap_or_default();
            if !self.device.config.exists() {
                state.forget(Collection::Settings);
            }
            *session = Some(state);
        }
        session
            .as_mut()
            .ok_or_else(|| Error::internal("no sync state"))
    }

    fn sync_once(&self) -> Result<()> {
        self.sync_with(&self.client)
    }

    pub(crate) fn sync_with(&self, remote: &dyn Remote) -> Result<()> {
        let mut session = self.session.lock();
        if self.signing_in.load(Ordering::SeqCst) || self.user()?.is_none() {
            return Ok(());
        }
        self.set_status(|s| s.syncing = true);
        let known = |device: &Device| -> Result<Vec<String>> {
            let accounts = device.store.list_accounts()?;
            Ok(accounts.into_iter().map(|a| a.email).collect())
        };
        let result: Result<_> = (|| {
            let before = known(&self.device)?;
            let state = self.state(&mut session)?;
            // Everything saved so far, which `forget` below changes.
            let saved = Mutex::new(state.clone());
            if state.has(Collection::Theme) && !self.device.themes.exists() {
                state.forget(Collection::Theme);
            }
            let result = sync(&self.device, remote, state, &|state| {
                let mut saved = saved.lock();
                let rows = state.rows_since(&saved)?;
                if !rows.is_empty() {
                    self.device.store.save_cloud_rows(&rows)?;
                    *saved = state.clone();
                }
                Ok(())
            });
            *state = saved.into_inner();
            let mut new = known(&self.device)?;
            new.retain(|email| !before.contains(email));
            Ok((result?, new))
        })();
        match result {
            Ok((report, new)) => {
                if report.received + report.sent > 0 {
                    tracing::info!(
                        received = report.received,
                        sent = report.sent,
                        "account sync: done"
                    );
                }
                self.set_status(|s| {
                    s.syncing = false;
                    s.synced_at = Some(Timestamp::now());
                    s.problem = None;
                    s.sign_in_again = false;
                });
                if !new.is_empty() {
                    self.events.publish(CloudEvent::Accounts(new));
                }
                Ok(())
            }
            Err(error) => {
                self.set_status(|s| {
                    s.syncing = false;
                    s.sign_in_again = error.needs_reauth();
                    s.problem = Some(explain(&error));
                });
                Err(error)
            }
        }
    }

    /// Remember who signed in. Somebody else's sync state means nothing to
    /// them.
    pub(crate) fn signed_in(&self, me: &Me) -> Result<()> {
        let mut session = self.session.lock();
        if self.user()?.is_none_or(|user| user.id != me.id) {
            self.forget(&mut session)?;
        }
        let user = User {
            id: me.id.clone(),
            email: me.email.clone(),
        };
        let json = serde_json::to_string(&user).map_err(Error::internal)?;
        self.device.store.set_setting(USER, &json)?;
        self.set_status(|s| {
            *s = Status {
                email: Some(me.email.clone()),
                ..Status::default()
            };
        });
        Ok(())
    }

    fn forget(&self, session: &mut Option<State>) -> Result<()> {
        let store = &self.device.store;
        store.delete_setting(USER)?;
        let rows: Vec<_> = store
            .cloud_rows()?
            .into_iter()
            .map(|(key, _)| (key, None))
            .collect();
        store.save_cloud_rows(&rows)?;
        *session = None;
        Ok(())
    }
}

fn explain(error: &Error) -> String {
    match error {
        Error::Network(_) => "rumomail.com cannot be reached.".into(),
        Error::RateLimited { .. } => "rumomail.com is busy.".into(),
        error if error.needs_reauth() => "This computer has been signed out.".into(),
        other => other.to_string(),
    }
}

/// What this computer is called in the list of devices.
fn device_name() -> String {
    let name = gethostname::gethostname().to_string_lossy().into_owned();
    let name = name.trim_end_matches(".local").replace('-', " ");
    match name.trim() {
        "" => "Computer".into(),
        name => name.chars().take(64).collect(),
    }
}

impl Cloud for Worker {
    fn status(&self) -> Status {
        self.status.lock().clone()
    }

    fn subscribe(&self) -> async_channel::Receiver<CloudEvent> {
        self.events.subscribe()
    }

    fn sign_in(&self, open: &dyn Fn(&str), cancel: &CancelToken) -> Result<String> {
        if self.signing_in.swap(true, Ordering::SeqCst) {
            return Err(Error::Auth("the browser is already open to sign in".into()));
        }
        // A sync that is running ends before the tokens change.
        drop(self.session.lock());
        let result = self
            .client
            .sign_in(&device_name(), open, cancel, &|me| self.signed_in(me))
            .map(|me| me.email);
        self.signing_in.store(false, Ordering::SeqCst);
        self.sync_now();
        result
    }

    fn sign_out(&self) -> Result<()> {
        let mut session = self.session.lock();
        // Here first: without it the tokens are never used again.
        self.forget(&mut session)?;
        self.set_status(|s| *s = Status::default());
        self.client.sign_out()
    }

    fn sync_now(&self) {
        self.send(Wake::Now);
    }

    fn look(&self) {
        self.send(Wake::Look);
    }

    fn changed(&self) {
        self.send(Wake::Changed);
    }

    fn account_url(&self) -> String {
        self.client.account_url()
    }
}
