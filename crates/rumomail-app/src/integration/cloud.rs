//! The optional rumomail.com account in the app: signing in and out, what
//! Settings and the introduction show of it, and the settings that sync.
//!
//! `rumomail_cloud` does the work on its own thread. The settings live on the
//! UI thread, so it asks for them there ([`UiSettings`], [`Request`]).

use crate::persist;
use crate::state::AppState;
use crate::theme::{FontOverrides, Theme, ThemeMode};
use crate::ui::components::toast::{self, Toast};
use crate::ui::settings::prefs::{self, Density, SendLaterTimes};
use gpui::{App, AppContext as _, Global, Task};
use rumomail_cloud::settings::{PREFERENCES, Sections, Settings, sections, set_section};
use rumomail_cloud::worker::{Cloud, CloudEvent, Status};
use rumomail_core::event::EventBus;
use rumomail_core::time::Timestamp;
use rumomail_core::{CancelToken, Error, Result, async_channel};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

// ---- settings ----

/// The sync wants the settings, or has new ones.
pub enum Request {
    Read(async_channel::Sender<Result<Sections>>),
    Write {
        new: Sections,
        /// What `new` was made from.
        was: Sections,
        reply: async_channel::Sender<Result<Sections>>,
    },
}

/// The app's settings, for the sync's thread.
pub struct UiSettings(async_channel::Sender<Request>);

impl UiSettings {
    pub fn new() -> (Self, async_channel::Receiver<Request>) {
        let (tx, rx) = async_channel::unbounded();
        (Self(tx), rx)
    }

    fn ask(
        &self,
        request: impl FnOnce(async_channel::Sender<Result<Sections>>) -> Request,
    ) -> Result<Sections> {
        let (tx, rx) = async_channel::bounded(1);
        let closed = |_| Error::Cancelled;
        self.0.send_blocking(request(tx)).map_err(closed)?;
        rx.recv_blocking().map_err(|_| Error::Cancelled)?
    }
}

impl Settings for UiSettings {
    fn read(&self) -> Result<Sections> {
        self.ask(Request::Read)
    }

    fn write(&self, new: &Sections, was: &Sections) -> Result<Sections> {
        self.ask(|reply| Request::Write {
            new: new.clone(),
            was: was.clone(),
            reply,
        })
    }
}

/// The settings that sync, as they are now.
pub fn read_settings(cx: &App) -> Result<Sections> {
    let mut config = AppState::get(cx).config.clone();
    // The window's own memory comes before the file (`app::run`).
    let saved = persist::get(cx);
    if let Some(theme) = saved.theme {
        config.ui.theme = theme;
    }
    if saved.theme_name.is_some() {
        config.ui.theme_name = saved.theme_name;
    }
    let mut all = sections(&config)?;
    let preferences = json!({
        "density": prefs::density(cx).as_setting(),
        "send_later": prefs::send_later(cx),
    });
    all.insert(PREFERENCES.to_owned(), preferences);
    Ok(all)
}

/// Take over settings from another computer, as if they had been changed in
/// Settings. Returns those that could be, as they are now. A section that is
/// no longer as it `was` has been changed here since, and stays.
pub fn write_settings(new: &Sections, was: &Sections, cx: &mut App) -> Result<Sections> {
    let mut config = AppState::get(cx).config.clone();
    let here = read_settings(cx)?;
    let mut taken = Vec::new();
    for (name, value) in new {
        if here.contains_key(name) && here.get(name) != was.get(name) {
            continue;
        }
        let result = if name == PREFERENCES {
            write_preferences(value, cx)
        } else {
            set_section(&mut config, name, value)
        };
        match result {
            Ok(()) => taken.push(name),
            Err(error) => tracing::warn!(%error, "account sync: settings of a newer version"),
        }
    }
    let ui = config.ui.clone();
    prefs::update_config(cx, move |current| *current = config);
    if taken.iter().any(|name| *name == "ui") {
        show_theme(&ui, cx);
    }
    let mut now = read_settings(cx)?;
    now.retain(|name, _| taken.contains(&name));
    Ok(now)
}

fn write_preferences(value: &Value, cx: &mut App) -> Result<()> {
    if let Some(density) = value["density"].as_str() {
        let density = Density::from_setting(density);
        if density != prefs::density(cx) {
            prefs::set_density(density, cx);
        }
    }
    if let Some(times) = value.get("send_later") {
        let times: SendLaterTimes =
            serde_json::from_value(times.clone()).map_err(|e| Error::Invalid(e.to_string()))?;
        if times != prefs::send_later(cx) {
            prefs::set_send_later(times, cx);
        }
    }
    Ok(())
}

fn show_theme(ui: &rumomail_core::config::UiConfig, cx: &mut App) {
    let saved = ui.clone();
    persist::update(cx, move |state| {
        state.theme = Some(saved.theme);
        state.theme_name = saved.theme_name;
    });
    if !cx.has_global::<Theme>() {
        return;
    }
    let mode = ThemeMode::from_config(&ui.theme);
    if Theme::get(cx).mode != mode {
        Theme::set_mode(mode, cx);
    }
    // A theme that is not here shows as the default and stays chosen.
    let name = ui.theme_name.as_deref().unwrap_or("default");
    if Theme::get(cx).id.as_ref() != name {
        let themes = crate::ui::settings::themes_dir(cx);
        Theme::set_by_id(name, themes.as_deref(), cx);
    }
    Theme::set_fonts(FontOverrides::from_ui_config(ui), cx);
    cx.refresh_windows();
}

// ---- the account ----

struct Handle {
    cloud: Arc<dyn Cloud>,
    /// The browser is open.
    signing_in: Option<CancelToken>,
    _tasks: Vec<Task<()>>,
}

impl Global for Handle {}

pub fn install(cloud: Arc<dyn Cloud>, requests: async_channel::Receiver<Request>, cx: &mut App) {
    let events = cloud.subscribe();
    let news = cx.spawn(async move |cx| {
        while let Ok(event) = events.recv().await {
            cx.update(|cx| match event {
                CloudEvent::Status => cx.refresh_windows(),
                CloudEvent::Accounts(accounts) => arrived(&accounts, cx),
            });
        }
    });
    let settings = cx.spawn(async move |cx| {
        while let Ok(request) = requests.recv().await {
            // The sync takes what it is told for what the next launch finds,
            // so the files have it first. Otherwise old settings would come
            // back then as edits, and go to every computer.
            let (answer, reply, saved) = cx.update(|cx| {
                let (answer, reply) = match request {
                    Request::Read(reply) => (read_settings(cx), reply),
                    Request::Write { new, was, reply } => {
                        let answer = write_settings(&new, &was, cx);
                        persist::flush(cx);
                        (answer, reply)
                    }
                };
                (answer, reply, prefs::saved(cx))
            });
            let answer = match saved.await {
                Ok(()) => answer,
                Err(error) => Err(error),
            };
            let _ = reply.try_send(answer);
        }
    });
    cx.set_global(Handle {
        cloud,
        signing_in: None,
        _tasks: vec![news, settings],
    });
}

/// The installed account; [`Scripted`] when there is none.
pub fn get(cx: &App) -> Arc<dyn Cloud> {
    match cx.try_global::<Handle>() {
        Some(handle) => handle.cloud.clone(),
        None => Arc::new(Scripted::default()),
    }
}

pub fn status(cx: &App) -> Status {
    cx.try_global::<Handle>()
        .map(|handle| handle.cloud.status())
        .unwrap_or_default()
}

pub fn signing_in(cx: &App) -> bool {
    cx.try_global::<Handle>()
        .is_some_and(|handle| handle.signing_in.is_some())
}

fn arrived(accounts: &[String], cx: &mut App) {
    let text = match accounts {
        [one] => format!("{one} is here. It needs its password once."),
        more => format!(
            "{} mail accounts are here. Each needs its password once.",
            more.len()
        ),
    };
    toast::show(Toast::success(text).duration(Duration::from_secs(8)), cx);
}

/// Open the browser to sign in. The outcome is a toast and [`status`].
pub fn sign_in(cx: &mut App) {
    if !cx.has_global::<Handle>() || signing_in(cx) {
        return;
    }
    let cancel = CancelToken::new();
    let handle = cx.global_mut::<Handle>();
    handle.signing_in = Some(cancel.clone());
    let cloud = handle.cloud.clone();
    cx.refresh_windows();
    let (urls, pages) = async_channel::unbounded::<String>();
    cx.spawn(async move |cx| {
        while let Ok(url) = pages.recv().await {
            cx.update(|cx| cx.open_url(&url));
        }
    })
    .detach();
    cx.spawn(async move |cx| {
        let stopped = cancel.clone();
        let result = cx
            .background_spawn(async move {
                cloud.sign_in(
                    &|url| {
                        let _ = urls.send_blocking(url.to_owned());
                    },
                    &cancel,
                )
            })
            .await;
        cx.update(|cx| {
            cx.global_mut::<Handle>().signing_in = None;
            match result {
                Ok(email) => {
                    cx.activate(true);
                    toast::show(Toast::success(format!("Signed in as {email}")), cx);
                }
                Err(_) if stopped.is_cancelled() => {}
                Err(error) => {
                    toast::show(Toast::error(format!("Could not sign in: {error}")), cx);
                }
            }
            cx.refresh_windows();
        });
    })
    .detach();
}

pub fn cancel(cx: &mut App) {
    if let Some(cancel) = cx
        .try_global::<Handle>()
        .and_then(|handle| handle.signing_in.as_ref())
    {
        cancel.cancel();
    }
}

pub fn sign_out(cx: &mut App) {
    let cloud = get(cx);
    cx.spawn(async move |cx| {
        let result = cx.background_spawn(async move { cloud.sign_out() }).await;
        cx.update(|cx| {
            match result {
                Ok(()) => toast::show(Toast::new("Signed out. Everything stays here."), cx),
                Err(error) => toast::show(
                    Toast::error(format!("Signed out, but not everything went: {error}")),
                    cx,
                ),
            };
        });
    })
    .detach();
}

pub fn sync_now(cx: &mut App) {
    get(cx).sync_now();
}

/// The user came back to the window.
pub fn look(cx: &App) {
    get(cx).look();
}

/// Plays the part without a server: for the demo and tests.
#[derive(Default)]
pub struct Scripted {
    pub delay: Duration,
    /// What signing in fails with.
    pub error: Option<String>,
    status: parking_lot::Mutex<Status>,
    events: EventBus<CloudEvent>,
}

impl Scripted {
    /// For `--demo`: takes about as long as the real thing.
    pub fn demo() -> Self {
        Self {
            delay: Duration::from_millis(1600),
            ..Self::default()
        }
    }

    pub fn set_status(&self, status: Status) {
        *self.status.lock() = status;
        self.events.publish(CloudEvent::Status);
    }

    /// Accounts came from another computer.
    pub fn deliver(&self, accounts: &[&str]) {
        let accounts = accounts.iter().map(|a| (*a).to_owned()).collect();
        self.events.publish(CloudEvent::Accounts(accounts));
    }
}

impl Cloud for Scripted {
    fn status(&self) -> Status {
        self.status.lock().clone()
    }

    fn subscribe(&self) -> async_channel::Receiver<CloudEvent> {
        self.events.subscribe()
    }

    fn sign_in(&self, _: &dyn Fn(&str), cancel: &CancelToken) -> Result<String> {
        let end = Instant::now() + self.delay;
        while Instant::now() < end {
            cancel.check()?;
            std::thread::sleep(Duration::from_millis(20));
        }
        if let Some(error) = &self.error {
            return Err(Error::Auth(error.clone()));
        }
        let email = "alex.morgan@example.com";
        self.set_status(Status {
            email: Some(email.into()),
            synced_at: Some(Timestamp::now()),
            ..Status::default()
        });
        Ok(email.into())
    }

    fn sign_out(&self) -> Result<()> {
        self.set_status(Status::default());
        Ok(())
    }

    fn sync_now(&self) {
        let mut status = self.status();
        status.synced_at = Some(Timestamp::now());
        self.set_status(status);
    }

    fn look(&self) {}

    fn changed(&self) {}

    fn account_url(&self) -> String {
        "https://rumomail.com/account".into()
    }
}
