//! Sorting new mail into channels, in the background.
//!
//! One thread runs `rumomail_learn::channels::sort_batch` until every recent
//! Inbox conversation is in a channel, then sleeps until mail or channels
//! change. New mail is sorted at once. A failure (Roder missing, signed out, offline) is kept as
//! [`ChannelSorter::problem`] for the sidebar and tried again later: after a
//! minute, then less and less often, or at once with [`ChannelSorter::retry`].

use super::SharedConfig;
use parking_lot::Mutex;
use rumomail_core::ai::{AiEngine, AiEvent, AiOutput, AiRequest, AiStatus, AiStream, AiTask};
use rumomail_core::channels::{ChannelBrief, FiledBy, MailBrief};
use rumomail_core::event::ServiceEvent;
use rumomail_core::otp::OneTimeCodeScanner;
use rumomail_core::service::MailService;
use rumomail_core::store::MailStore;
use rumomail_core::{CancelToken, Error, Message, Result, ThreadKey, async_channel};
use rumomail_learn::channels::{ReadText, Sorter, sort_batch};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How much is sorted for a user RumoMail 0.4.0 asked, who chose neither all
/// existing mail nor new mail only.
const UNASKED_WINDOW: usize = 200;
const FIRST_RETRY: Duration = Duration::from_secs(60);
const LAST_RETRY: Duration = Duration::from_secs(30 * 60);

enum Wake {
    /// Mail or channels changed.
    Changed,
    /// The user asked, or the settings changed.
    Now,
}

pub struct ChannelSorter {
    store: Arc<dyn MailStore>,
    service: Arc<dyn MailService>,
    scanner: Arc<dyn OneTimeCodeScanner>,
    engine: Arc<dyn AiEngine>,
    config: SharedConfig,
    problem: Mutex<Option<String>>,
    wake: Mutex<Option<mpsc::Sender<Wake>>>,
    stop: AtomicBool,
}

impl ChannelSorter {
    pub fn new(
        store: Arc<dyn MailStore>,
        service: Arc<dyn MailService>,
        scanner: Arc<dyn OneTimeCodeScanner>,
        engine: Arc<dyn AiEngine>,
        config: SharedConfig,
    ) -> Self {
        Self {
            store,
            service,
            scanner,
            engine,
            config,
            problem: Mutex::new(None),
            wake: Mutex::new(None),
            stop: AtomicBool::new(false),
        }
    }

    /// Run on threads of its own until [`Self::stop`].
    pub fn spawn(self: &Arc<Self>) -> std::io::Result<()> {
        let (tx, rx) = mpsc::channel();
        *self.wake.lock() = Some(tx.clone());
        let events = self.service.subscribe();
        std::thread::Builder::new()
            .name("rumomail-channel-events".into())
            .spawn(move || {
                while let Ok(event) = events.recv_blocking() {
                    let relevant = matches!(
                        event,
                        ServiceEvent::ThreadsChanged { .. }
                            | ServiceEvent::NewMail { .. }
                            | ServiceEvent::ChannelsChanged
                    );
                    if relevant && tx.send(Wake::Changed).is_err() {
                        break;
                    }
                }
            })?;
        let this = self.clone();
        std::thread::Builder::new()
            .name("rumomail-channels".into())
            .spawn(move || this.run(&rx))?;
        Ok(())
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.retry();
        *self.wake.lock() = None;
    }

    /// Sort now: the settings changed, or the user asked to try again.
    pub fn retry(&self) {
        if let Some(tx) = self.wake.lock().as_ref() {
            let _ = tx.send(Wake::Now);
        }
    }

    /// Why mail is not being sorted, while that is so.
    pub fn problem(&self) -> Option<String> {
        self.problem.lock().clone()
    }

    fn run(&self, rx: &mpsc::Receiver<Wake>) {
        let mut due = Some(Instant::now());
        let mut failures = 0u32;
        loop {
            let wake = match due {
                Some(at) => rx.recv_timeout(at.saturating_duration_since(Instant::now())),
                None => rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
            };
            if self.stop.load(Ordering::SeqCst) {
                return;
            }
            match wake {
                // After a failure, new mail waits for the next try.
                Ok(Wake::Changed) if due.is_some() => continue,
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
            // One pass sees everything that changed until now. Mail that comes
            // while it runs is sorted together in the next.
            while rx.try_recv().is_ok() {}
            due = match self.sort() {
                Ok(()) => {
                    failures = 0;
                    self.set_problem(None);
                    None
                }
                Err(error) => {
                    tracing::warn!(%error, "channels: sorting paused");
                    self.set_problem(Some(match error {
                        Error::Ai(message) => message,
                        other => other.to_string(),
                    }));
                    let wait = FIRST_RETRY * 2u32.pow(failures.min(5));
                    failures += 1;
                    Some(Instant::now() + wait.min(LAST_RETRY))
                }
            };
        }
    }

    fn sort(&self) -> Result<()> {
        if self.enabled() {
            self.service.ensure_starter_channels()?;
        }
        while self.enabled() && !self.stop.load(Ordering::SeqCst) {
            let config = self.config.read().channels.clone();
            let read = |m: &Message| self.read_text(m);
            let sorted = sort_batch(&Sorter {
                mail: self.store.as_ref(),
                scanner: self.scanner.as_ref(),
                engine: self.engine.as_ref(),
                model: config.model.unwrap_or_else(default_model),
                read: config.read_text.then_some(&read as &ReadText<'_>),
                since: config.since,
                window: (!config.read_text).then_some(UNASKED_WINDOW),
                file: &|threads| self.service.file_threads(threads, FiledBy::Sorter),
                learn: &|notes, upto| self.service.save_channel_notes(notes, upto),
            })?;
            if sorted == 0 {
                break;
            }
        }
        Ok(())
    }

    /// A message as the reader shows it, downloaded if need be.
    fn read_text(&self, m: &Message) -> Option<String> {
        let cached = || self.store.get_body(m.account_id, &m.id).ok().flatten();
        let body = cached().or_else(|| {
            let key = ThreadKey::new(m.account_id, m.thread_id.clone());
            self.service.load_thread(&key).ok()?;
            cached()
        })?;
        Some(self.service.render_body(&body).to_plain_text())
    }

    fn enabled(&self) -> bool {
        self.config.read().channels.enabled
    }

    fn set_problem(&self, problem: Option<String>) {
        let changed = {
            let mut current = self.problem.lock();
            let changed = *current != problem;
            *current = problem;
            changed
        };
        if changed {
            self.service.channels_changed(Vec::new());
        }
    }
}

fn default_model() -> String {
    let provider =
        rumomail_ai::sandbox::RoderHome::from_env().and_then(|home| home.configured_provider());
    rumomail_ai::models::channel_sorter_model(provider.as_deref())
}

/// Stands in for the model in `--demo`, which never asks the real Roder:
/// mail goes where the user put that sender's mail, else by a few keywords.
pub struct DemoSorter;

impl AiEngine for DemoSorter {
    fn status(&self) -> AiStatus {
        AiStatus::Available {
            version: "demo".into(),
        }
    }

    fn start(&self, request: AiRequest) -> Result<AiStream> {
        let AiTask::FileInChannels { channels, mail } = &request.task else {
            return Err(Error::Ai("the demo only sorts mail".into()));
        };
        let answer: serde_json::Map<String, serde_json::Value> = mail
            .iter()
            .enumerate()
            .map(|(ix, mail)| ((ix + 1).to_string(), demo_channel(channels, mail).into()))
            .collect();
        let (tx, rx) = async_channel::unbounded();
        let _ = tx.try_send(AiEvent::Done {
            output: AiOutput::Text {
                text: serde_json::Value::Object(answer).to_string(),
            },
        });
        Ok(AiStream::new(rx, CancelToken::new()))
    }
}

fn demo_channel(channels: &[ChannelBrief], mail: &MailBrief) -> String {
    let taught = channels
        .iter()
        .find(|c| c.examples.iter().any(|e| e.from == mail.from));
    if let Some(channel) = taught {
        return channel.name.clone();
    }
    let subject = mail.subject.to_lowercase();
    let from = mail.from.to_lowercase();
    let any = |text: &str, words: &[&str]| words.iter().any(|w| text.contains(w));
    let name = if any(
        &subject,
        &[
            "receipt", "invoice", "order", "booking", "payment", "delivery",
        ],
    ) {
        "receipts"
    } else if mail.bulk || any(&from, &["newsletter", "digest", "news@"]) {
        "newsletters"
    } else if any(&from, &["noreply", "no-reply", "notification", "alerts@"]) {
        "notifications"
    } else {
        "general"
    };
    name.to_owned()
}
