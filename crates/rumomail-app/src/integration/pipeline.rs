//! New mail to the Mac: one-time codes, notifications, the notch popup, the
//! Dock badge and the widget snapshot (`ARCHITECTURE.md` §16).
//!
//! [`Pipeline`] is plain blocking code over the platform *traits*, so the
//! end-to-end tests run it with the recording fakes and the app runs it with
//! AppKit behind the same calls. [`Pipeline::spawn`] gives it its own thread:
//! nothing here ever runs on the UI thread, and the UI thread never waits
//! for it.
//!
//! One-time codes are held only in memory (`last_code`, for "copy again"),
//! are never logged, and never reach the widget snapshot.

use super::SharedConfig;
use parking_lot::Mutex;
use rumomail_core::config::AppConfig;
use rumomail_core::event::{EventBus, ServiceEvent};
use rumomail_core::ids::{AccountId, LabelId, MessageId, ThreadId, ThreadKey};
use rumomail_core::model::{Account, Message, system_labels};
use rumomail_core::mutation::MailAction;
use rumomail_core::notify::NotificationAuthorization;
use rumomail_core::notify::{CodeNotification, MailNotification, NotifyRule, should_notify_sender};
use rumomail_core::otp::{OneTimeCode, OneTimeCodeScanner, OtpInput, OtpPostAction};
use rumomail_core::platform::{
    Clipboard, ClipboardToken, NotchContent, NotchPresenter, NotchRequest, Notifier, PlatformEvent,
    WidgetSnapshot, WidgetWriter,
};
use rumomail_core::query::{AccountScope, PageRequest, ThreadQuery};
use rumomail_core::service::MailService;
use rumomail_core::time::Timestamp;
use rumomail_core::{Error, Result};
use rumomail_platform::clipboard::{AutoClear, auto_clear};
use rumomail_platform::widget::{AccountFeed, build_snapshot};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

/// How long changes are collected before the badge and widget are rebuilt.
const SUMMARY_DEBOUNCE: Duration = Duration::from_millis(350);

/// The platform services the pipeline drives.
#[derive(Clone)]
pub struct PlatformDeps {
    pub scanner: Arc<dyn OneTimeCodeScanner>,
    pub clipboard: Arc<dyn Clipboard>,
    pub notch: Arc<dyn NotchPresenter>,
    pub notifier: Arc<dyn Notifier>,
    /// `None`: this instance does not feed the widget (demo mode, tests).
    pub widget: Option<Arc<dyn WidgetWriter>>,
    pub events: Arc<EventBus<PlatformEvent>>,
    /// SIGTERM / SIGINT / SIGHUP handling (C1): the code on the clipboard is
    /// registered here so it is cleared when the process is told to end.
    /// `None` in tests (signal handlers are per process).
    #[cfg(unix)]
    pub termination: Option<rumomail_platform::signals::Termination>,
}

/// The most recent code, kept for "copy the last code again".
struct LastCode {
    code: OneTimeCode,
    message_id: MessageId,
}

#[derive(Default)]
struct State {
    last_code: Option<LastCode>,
    /// Threads in which a code was detected (their widget snippet is blank).
    code_threads: HashMap<AccountId, Vec<ThreadId>>,
    auto_clear: Option<(AutoClear, ClipboardToken)>,
    last_snapshot: Option<WidgetSnapshot>,
    badge: Option<u32>,
    /// Threads with a delivered notification, withdrawn once read.
    notified: HashSet<ThreadKey>,
}

pub struct Pipeline {
    deps: PlatformDeps,
    service: Arc<dyn MailService>,
    config: SharedConfig,
    /// Learned rules are applied to new mail before it is announced.
    learning: parking_lot::RwLock<Option<Arc<super::learning::LearningStack>>>,
    state: Mutex<State>,
    stop: AtomicBool,
    wake: Mutex<Option<mpsc::Sender<Wake>>>,
}

enum Wake {
    Service(ServiceEvent),
    Platform(PlatformEvent),
    Stop,
}

fn local_minute_of_day() -> u16 {
    use chrono::Timelike;
    let now = chrono::Local::now();
    (now.hour() * 60 + now.minute()) as u16
}

impl Pipeline {
    pub fn new(deps: PlatformDeps, service: Arc<dyn MailService>, config: SharedConfig) -> Self {
        Self {
            deps,
            service,
            config,
            learning: parking_lot::RwLock::new(None),
            state: Mutex::new(State::default()),
            stop: AtomicBool::new(false),
            wake: Mutex::new(None),
        }
    }

    /// Apply the learned rules to new mail from now on.
    pub fn set_learning(&self, learning: Arc<super::learning::LearningStack>) {
        *self.learning.write() = Some(learning);
    }

    /// Post one of the heartbeat's notes, unless notifications are off or
    /// it is quiet hours. Returns whether it was posted.
    pub fn post_note(&self, text: &str) -> bool {
        let config = self.config();
        let notifications = &config.notifications;
        if !notifications.enabled || notifications.quiet_hours.contains(local_minute_of_day()) {
            return false;
        }
        let note = rumomail_core::notify::NoteNotification {
            identifier: "heartbeat".to_owned(),
            title: "RumoMail noticed".to_owned(),
            body: text.to_owned(),
            sound: false,
        };
        match self.deps.notifier.post_note(&note) {
            Ok(()) => true,
            Err(error) => {
                note_notifier_error(&error);
                false
            }
        }
    }

    pub fn events(&self) -> &Arc<EventBus<PlatformEvent>> {
        &self.deps.events
    }

    pub fn scanner(&self) -> Arc<dyn OneTimeCodeScanner> {
        self.deps.scanner.clone()
    }

    fn config(&self) -> AppConfig {
        self.config.read().clone()
    }

    fn publish(&self, event: PlatformEvent) {
        self.deps.events.publish(event);
    }

    // ---- running ----

    /// Run on a dedicated thread until [`Pipeline::stop`]. Subscribes to the
    /// service and to platform events before returning, so nothing published
    /// after this call is missed.
    pub fn spawn(self: &Arc<Self>) -> std::io::Result<()> {
        let (tx, rx) = mpsc::channel::<Wake>();
        *self.wake.lock() = Some(tx.clone());
        let service_events = self.service.subscribe();
        let platform_events = self.deps.events.subscribe();
        let forward = tx.clone();
        std::thread::Builder::new()
            .name("rumomail-platform-mail".into())
            .spawn(move || {
                while let Ok(event) = service_events.recv_blocking() {
                    if forward.send(Wake::Service(event)).is_err() {
                        break;
                    }
                }
            })?;
        std::thread::Builder::new()
            .name("rumomail-platform-events".into())
            .spawn(move || {
                while let Ok(event) = platform_events.recv_blocking() {
                    if tx.send(Wake::Platform(event)).is_err() {
                        break;
                    }
                }
            })?;
        let this = self.clone();
        std::thread::Builder::new()
            .name("rumomail-platform".into())
            .spawn(move || this.run(rx))?;
        Ok(())
    }

    fn run(&self, rx: mpsc::Receiver<Wake>) {
        // The badge and widget reflect the cache as soon as the app is up.
        let mut dirty = true;
        loop {
            let next = if dirty {
                match rx.recv_timeout(SUMMARY_DEBOUNCE) {
                    Ok(wake) => Some(wake),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            } else {
                match rx.recv() {
                    Ok(wake) => Some(wake),
                    Err(_) => return,
                }
            };
            if self.stop.load(Ordering::SeqCst) {
                return;
            }
            match next {
                Some(Wake::Stop) => return,
                Some(Wake::Service(event)) => {
                    if self.handle_service_event(&event) {
                        dirty = true;
                    }
                }
                Some(Wake::Platform(event)) => self.handle_platform_event(&event),
                None => {
                    dirty = false;
                    if let Err(error) = self.refresh_summary() {
                        tracing::warn!(%error, "could not refresh the badge and widget");
                    }
                }
            }
        }
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(tx) = self.wake.lock().take() {
            let _ = tx.send(Wake::Stop);
        }
        // A code must not outlive the app on the clipboard: clear it now
        // instead of leaving a timer that dies with the process.
        if let Some((pending, token)) = self.state.lock().auto_clear.take() {
            pending.cancel();
            // Clears only if the clipboard still holds the code, and stops
            // the watchdog helper.
            let _ = self.deps.clipboard.clear_on_exit(token);
        }
        #[cfg(unix)]
        if let Some(termination) = &self.deps.termination {
            termination.release_clipboard();
        }
        self.deps.notch.dismiss();
    }

    // ---- service events ----

    /// React to one service event. Returns true when the unread summary
    /// (badge, widget) may have changed.
    pub fn handle_service_event(&self, event: &ServiceEvent) -> bool {
        match event {
            ServiceEvent::NewMail {
                account_id,
                message_ids,
            } => {
                if let Err(error) = self.on_new_mail(*account_id, message_ids) {
                    tracing::warn!(%error, "new-mail handling failed");
                }
                true
            }
            ServiceEvent::AccountAdded { .. } => {
                // The first account is the moment notifications start to
                // mean something: ask now, not at a cold launch.
                self.request_notification_permission();
                true
            }
            ServiceEvent::ThreadsChanged { .. }
            | ServiceEvent::LabelsChanged { .. }
            | ServiceEvent::AccountsChanged => true,
            _ => false,
        }
    }

    /// Ask macOS for permission to post notifications, if the user has not
    /// been asked yet, notifications are on and there is an account to be
    /// notified about. Non-blocking; safe to call repeatedly.
    pub fn request_notification_permission(&self) {
        if !self.config().notifications.enabled {
            return;
        }
        let has_account = self
            .service
            .store()
            .list_accounts()
            .is_ok_and(|accounts| !accounts.is_empty());
        if has_account
            && self.deps.notifier.authorization() == NotificationAuthorization::NotDetermined
        {
            self.deps.notifier.request_authorization();
        }
    }

    /// Step 1 and 2 of the pipeline for a batch of just-arrived messages.
    pub fn on_new_mail(&self, account_id: AccountId, message_ids: &[MessageId]) -> Result<()> {
        let config = self.config();
        let store = self.service.store();
        let Some(account) = store.get_account(account_id)? else {
            return Ok(());
        };
        let label_rules: Vec<(LabelId, NotifyRule)> = store
            .list_labels(account_id)?
            .into_iter()
            .filter_map(|label| label.local.notify.map(|rule| (label.id, rule)))
            .collect();
        let minute = local_minute_of_day();
        let now = Timestamp::now();

        let mut arrived: Vec<Message> = Vec::new();
        for id in message_ids {
            let Some(message) = store.get_message(account_id, id)? else {
                continue;
            };
            if config.otp.enabled
                && let Some(code) = self.detect_code(&config, &message, now)
            {
                self.handle_code(&config, &account, &message, code, minute);
                continue;
            }
            arrived.push(message);
        }
        // Learned rules (labels, archiving) before announcing: mail a rule
        // keeps out of the Inbox is not announced.
        let learning = self.learning.read().clone();
        let quiet = learning
            .map(|learning| learning.on_new_mail(&arrived))
            .unwrap_or_default();
        let mut to_notify: Vec<Message> = Vec::new();
        for message in arrived {
            if quiet.contains(&ThreadKey::new(
                message.account_id,
                message.thread_id.clone(),
            )) {
                continue;
            }
            // A18: a VIP's mail is announced whatever the rules say (the
            // master switch and quiet hours still hold). Codes were handled
            // above and never reach this point.
            let vip = store.is_vip(&message.from.email).unwrap_or(false);
            if should_notify_sender(
                &config.notifications,
                account.notify,
                &label_rules,
                &message.label_ids,
                minute,
                vip,
            ) {
                to_notify.push(message);
            }
        }
        self.notify_mail(&config, &account, to_notify);
        Ok(())
    }

    /// Look for a code in a message that just arrived. The body is fetched
    /// only when it is not cached and the message is recent enough to act on.
    fn detect_code(
        &self,
        config: &AppConfig,
        message: &Message,
        now: Timestamp,
    ) -> Option<OneTimeCode> {
        if now.since(message.date) > Duration::from_secs(config.otp.max_age_secs) {
            return None;
        }
        let store = self.service.store();
        let mut body = store
            .get_body(message.account_id, &message.id)
            .ok()
            .flatten();
        if body.is_none() {
            let key = ThreadKey::new(message.account_id, message.thread_id.clone());
            if self.service.load_thread(&key).is_ok() {
                body = store
                    .get_body(message.account_id, &message.id)
                    .ok()
                    .flatten();
            }
        }
        let html_text = body
            .as_ref()
            .filter(|body| body.html.as_deref().is_some_and(|html| !html.is_empty()))
            .map(|body| self.service.render_body(body).to_plain_text());
        let code = self.deps.scanner.detect(&OtpInput {
            from_name: message.from.name.as_deref().filter(|name| !name.is_empty()),
            from_email: &message.from.email,
            subject: &message.subject,
            plain: body.as_ref().and_then(|body| body.plain.as_deref()),
            html_text: html_text.as_deref(),
            snippet: &message.snippet,
        })?;
        config
            .otp
            .should_act(&code, true, message.date, now)
            .then_some(code)
    }

    fn handle_code(
        &self,
        config: &AppConfig,
        account: &Account,
        message: &Message,
        code: OneTimeCode,
        minute: u16,
    ) {
        let thread = ThreadKey::new(message.account_id, message.thread_id.clone());
        self.publish(PlatformEvent::CodeDetected {
            account_id: message.account_id,
            thread_id: message.thread_id.clone(),
            message_id: message.id.clone(),
            service: code.service.clone(),
            confidence: code.confidence,
        });

        let copied = config.otp.auto_copy && self.copy_code(config, &code, &message.id);

        if config.notch.enabled {
            let request = NotchRequest {
                content: NotchContent::OneTimeCode {
                    code: code.clone(),
                    copied,
                },
                account_label: account.tag().to_owned(),
                account_color: account.tag_color(),
                thread: thread.clone(),
                message_id: message.id.clone(),
                duration_ms: config.notch.duration_ms,
            };
            match self.deps.notch.show(&request) {
                Ok(()) => self.publish(PlatformEvent::NotchShown { request }),
                Err(error) => tracing::warn!(%error, "could not show the code popup"),
            }
        }

        // Codes ignore quiet hours for the popup, not for the notification.
        if config.otp.notify
            && config.notifications.enabled
            && !config.notifications.quiet_hours.contains(minute)
        {
            let service = code.service.clone().unwrap_or_else(|| {
                message
                    .from
                    .name
                    .clone()
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or_else(|| message.from.email.clone())
            });
            let notification = CodeNotification {
                account_id: message.account_id,
                account_label: account.tag().to_owned(),
                thread_id: message.thread_id.clone(),
                message_id: message.id.clone(),
                service,
                code: config
                    .otp
                    .show_code_in_notification
                    .then(|| code.display.clone()),
                copied,
            };
            match self.deps.notifier.post_code(&notification) {
                Ok(()) => {
                    self.state.lock().notified.insert(thread.clone());
                    self.publish(PlatformEvent::CodeNotificationPosted {
                        account_id: message.account_id,
                        message_id: message.id.clone(),
                    });
                }
                Err(error) => note_notifier_error(&error),
            }
        }

        let post_action = match config.otp.post_action {
            OtpPostAction::None => None,
            OtpPostAction::MarkRead => Some(MailAction::SetRead {
                threads: vec![thread.clone()],
                read: true,
            }),
            OtpPostAction::Archive => Some(MailAction::Archive {
                threads: vec![thread.clone()],
            }),
        };
        if let Some(action) = post_action
            && let Err(error) = self.service.apply(&action)
        {
            tracing::warn!(%error, "could not tidy up the code message");
        }

        let mut state = self.state.lock();
        state
            .code_threads
            .entry(message.account_id)
            .or_default()
            .push(message.thread_id.clone());
        state.last_code = Some(LastCode {
            code,
            message_id: message.id.clone(),
        });
    }

    /// Put a code on the clipboard (concealed) and arm the auto-clear.
    fn copy_code(&self, config: &AppConfig, code: &OneTimeCode, message_id: &MessageId) -> bool {
        let token = match self.deps.clipboard.copy_concealed(&code.code) {
            Ok(token) => token,
            Err(error) => {
                tracing::warn!(%error, "could not copy the code");
                return false;
            }
        };
        self.publish(PlatformEvent::CodeCopied {
            message_id: message_id.clone(),
        });
        // C1: the code must not outlive the app. The detached watchdog
        // clears it if the app dies (crash, SIGKILL) or the deadline passes;
        // the signal handler clears it on SIGTERM / SIGINT. Only when the
        // user wants codes cleared at all.
        match config.otp.auto_clear_after() {
            Some(delay) => {
                if let Err(error) = self
                    .deps
                    .clipboard
                    .arm_watchdog(token, Timestamp::now().plus(delay))
                {
                    tracing::warn!(%error, "the clipboard watchdog could not be started");
                }
                #[cfg(unix)]
                if let Some(termination) = &self.deps.termination {
                    termination.guard_clipboard(self.deps.clipboard.clone(), token);
                }
            }
            None => {
                self.deps.clipboard.disarm_watchdog();
                #[cfg(unix)]
                if let Some(termination) = &self.deps.termination {
                    termination.release_clipboard();
                }
            }
        }
        let pending = config.otp.auto_clear_after().map(|delay| {
            let timer = auto_clear(
                self.deps.clipboard.clone(),
                token,
                delay,
                Some(self.deps.events.clone()),
            );
            (timer, token)
        });
        // A newer code replaces the clipboard content; the older timer would
        // find a different change count anyway, so just drop it.
        if let Some((old, _)) = std::mem::replace(&mut self.state.lock().auto_clear, pending) {
            old.cancel();
        }
        true
    }

    /// Copy the most recent code again (`cmd-shift-v`). Returns the service
    /// name to show, or `None` when no code has arrived in this session.
    pub fn copy_last_code(&self) -> Result<Option<String>> {
        let (code, message_id) = match &self.state.lock().last_code {
            Some(last) => (last.code.clone(), last.message_id.clone()),
            None => return Ok(None),
        };
        let config = self.config();
        if !self.copy_code(&config, &code, &message_id) {
            return Err(Error::Internal("the clipboard refused the code".into()));
        }
        Ok(Some(
            code.service.unwrap_or_else(|| "One-time code".to_owned()),
        ))
    }

    fn notify_mail(&self, config: &AppConfig, account: &Account, messages: Vec<Message>) {
        if messages.is_empty() {
            return;
        }
        let preview = config.notifications.show_preview;
        let sender_of = |message: &Message| {
            message
                .from
                .name
                .clone()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| message.from.email.clone())
        };
        let build = |message: &Message| MailNotification {
            account_id: message.account_id,
            account_label: account.tag().to_owned(),
            thread_id: message.thread_id.clone(),
            message_id: message.id.clone(),
            sender: sender_of(message),
            subject: if preview {
                message.subject.clone()
            } else {
                "New message".to_owned()
            },
            snippet: if preview {
                message.snippet.clone()
            } else {
                String::new()
            },
            sound: config.notifications.sound,
        };

        let limit = config.notifications.max_per_sync.max(1) as usize;
        let notifications: Vec<MailNotification> = if messages.len() > limit {
            // One summary for the whole batch, anchored on the newest message.
            let newest = messages
                .iter()
                .max_by_key(|message| message.date)
                .unwrap_or(&messages[0]);
            let mut senders: Vec<String> = Vec::new();
            for message in &messages {
                let sender = sender_of(message);
                if !senders.contains(&sender) {
                    senders.push(sender);
                }
            }
            let shown = senders.iter().take(3).cloned().collect::<Vec<_>>();
            let more = senders.len() - shown.len();
            let from = if more > 0 {
                format!("{} and {more} more", shown.join(", "))
            } else {
                shown.join(", ")
            };
            vec![MailNotification {
                sender: format!("{} new messages", messages.len()),
                subject: format!("From {from}"),
                snippet: String::new(),
                ..build(newest)
            }]
        } else {
            messages.iter().map(build).collect()
        };

        for notification in &notifications {
            match self.deps.notifier.post_mail(notification) {
                Ok(()) => {
                    self.state.lock().notified.insert(notification.thread_key());
                    self.publish(PlatformEvent::MailNotificationPosted {
                        account_id: notification.account_id,
                        message_id: notification.message_id.clone(),
                    });
                }
                Err(error) => note_notifier_error(&error),
            }
        }

        if config.notifications.notch_for_new_mail
            && config.notch.enabled
            && let Some(first) = notifications.first()
        {
            let request = NotchRequest {
                content: NotchContent::NewMail {
                    sender: first.sender.clone(),
                    subject: first.subject.clone(),
                    snippet: first.snippet.clone(),
                },
                account_label: account.tag().to_owned(),
                account_color: account.tag_color(),
                thread: first.thread_key(),
                message_id: first.message_id.clone(),
                duration_ms: config.notch.duration_ms,
            };
            if self.deps.notch.show(&request).is_ok() {
                self.publish(PlatformEvent::NotchShown { request });
            }
        }
    }

    // ---- platform events ----

    /// Notification buttons that need no window (Archive, Mark as Read) go
    /// straight to the service, which queues them in the outbox. Opening a
    /// thread or a reply is the UI's part (`integration::ui`).
    pub fn handle_platform_event(&self, event: &PlatformEvent) {
        match event {
            // Wake from sleep, network change, focus: the sync workers
            // adapt their pace or sync at once.
            PlatformEvent::SystemActivity { activity } => {
                self.service.note_activity(*activity);
            }
            // The timer cleared the code (or found it replaced): nothing is
            // left to guard.
            PlatformEvent::ClipboardAutoClear { .. } => {
                self.state.lock().auto_clear = None;
                #[cfg(unix)]
                if let Some(termination) = &self.deps.termination {
                    termination.release_clipboard();
                }
            }
            // The popup put the code back itself; arm the clear timer, the
            // watchdog and the signal guard for that new copy.
            PlatformEvent::NotchInteracted {
                interaction: rumomail_core::platform::NotchInteraction::CopyAgain,
                ..
            } => {
                if let Err(error) = self.copy_last_code() {
                    tracing::warn!(%error, "could not re-arm the code's auto-clear");
                }
            }
            _ => {}
        }
        if let PlatformEvent::NotificationActivated { response } = event {
            if let Some(action) = response.mail_action()
                && let Err(error) = self.service.apply(&action)
            {
                tracing::warn!(%error, "a notification action could not be applied");
            }
            self.deps.notifier.withdraw_thread(&response.thread);
            self.state.lock().notified.remove(&response.thread);
        }
    }

    // ---- badge and widget ----

    /// Step 3: recompute the unread count, withdraw notifications of threads
    /// that were read elsewhere, rebuild the widget snapshot if it changed.
    pub fn refresh_summary(&self) -> Result<()> {
        let config = self.config();
        let store = self.service.store();
        let accounts = store.list_accounts()?;

        let mut unread_by_account: Vec<u32> = Vec::with_capacity(accounts.len());
        for account in &accounts {
            let unread = store
                .get_label(account.id, &LabelId::new(system_labels::INBOX))?
                .map_or(0, |label| label.threads_unread);
            unread_by_account.push(unread);
        }
        let total: u32 = unread_by_account.iter().sum();
        let badge = if config.notifications.dock_badge {
            total
        } else {
            0
        };
        if self.state.lock().badge != Some(badge) {
            self.deps.notifier.set_badge(badge);
            self.state.lock().badge = Some(badge);
            self.publish(PlatformEvent::BadgeChanged { unread: badge });
        }

        // Withdraw notifications whose thread is no longer unread (or gone).
        let notified: Vec<ThreadKey> = self.state.lock().notified.iter().cloned().collect();
        if !notified.is_empty() {
            let summaries = store.get_thread_summaries(&notified)?;
            for key in notified {
                let still_unread = summaries
                    .iter()
                    .any(|summary| summary.key == key && summary.unread);
                if !still_unread {
                    self.deps.notifier.withdraw_thread(&key);
                    self.state.lock().notified.remove(&key);
                }
            }
        }

        let Some(writer) = &self.deps.widget else {
            return Ok(());
        };
        let mut threads = Vec::with_capacity(accounts.len());
        for account in &accounts {
            let query = ThreadQuery::inbox(AccountScope::One(account.id));
            let page = store.list_threads(
                &query,
                &PageRequest::top(WidgetSnapshot::MAX_THREADS_PER_ACCOUNT as u32),
            )?;
            threads.push(page.threads);
        }
        let code_threads = self.state.lock().code_threads.clone();
        let none: Vec<ThreadId> = Vec::new();
        let feeds: Vec<AccountFeed<'_>> = accounts
            .iter()
            .enumerate()
            .map(|(index, account)| AccountFeed {
                account,
                unread: unread_by_account[index],
                threads: &threads[index],
                code_threads: code_threads.get(&account.id).unwrap_or(&none),
            })
            .collect();
        let snapshot = build_snapshot(&feeds, Timestamp::now());
        let unchanged = self
            .state
            .lock()
            .last_snapshot
            .as_ref()
            .is_some_and(|last| last.same_content(&snapshot));
        if !unchanged {
            writer.write(&snapshot)?;
            let total_unread = snapshot.total_unread;
            self.state.lock().last_snapshot = Some(snapshot);
            self.publish(PlatformEvent::WidgetSnapshotWritten { total_unread });
        }
        Ok(())
    }
}

/// Notifications are unavailable outside an app bundle; that is expected
/// under `cargo run` and not worth a warning per message.
fn note_notifier_error(error: &Error) {
    tracing::debug!(%error, "notification not posted");
}
