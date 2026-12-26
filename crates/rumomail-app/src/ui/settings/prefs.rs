//! Settings plumbing that is not a view: changing and persisting the
//! configuration, list density, and the hooks through which the parts of
//! Settings that depend on other crates (the MCP server) get their data.
//!
//! * [`update_config`] changes `AppState::config`, tells the listeners
//!   registered with [`on_config_changed`] (the integration layer rebuilds
//!   or reconfigures services there) and writes `config.toml` off the UI
//!   thread. In demo mode nothing is written.
//! * [`set_density`] changes the thread-list row height for every window
//!   and remembers it in the store's settings table (`ui.density`).
//! * [`install`] is idempotent and cheap; the views of this module call it,
//!   so start-up code does not have to (calling it from `app::init` makes
//!   the saved density apply before the first frame).

use crate::state::AppState;
use crate::theme::Theme;
use gpui::{App, AppContext as _, Global, Pixels, Subscription, Task, px};
use parking_lot::Mutex;
use rumomail_core::config::AppConfig;
use rumomail_core::mcp::McpServerStatus;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Store settings key for [`Density`].
pub const DENSITY_KEY: &str = "ui.density";

/// How tall thread-list rows are.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Density {
    #[default]
    Comfortable,
    Compact,
}

impl Density {
    pub const ALL: [Density; 2] = [Density::Comfortable, Density::Compact];

    pub fn label(self) -> &'static str {
        match self {
            Density::Comfortable => "Comfortable",
            Density::Compact => "Compact",
        }
    }

    pub fn as_setting(self) -> &'static str {
        match self {
            Density::Comfortable => "comfortable",
            Density::Compact => "compact",
        }
    }

    pub fn from_setting(value: &str) -> Density {
        match value.trim().to_ascii_lowercase().as_str() {
            "compact" => Density::Compact,
            _ => Density::Comfortable,
        }
    }

    /// Height of one thread-list row (`Theme::row_height`).
    pub fn row_height(self) -> Pixels {
        match self {
            Density::Comfortable => px(54.),
            Density::Compact => px(44.),
        }
    }
}

/// Store-settings key of [`SendLaterTimes`] (JSON).
pub const SEND_LATER_KEY: &str = "compose.send_later";

/// What "morning", "afternoon" and "evening" mean when a message is
/// scheduled: minutes of the local day. The composer's send-later picker
/// reads them with [`send_later`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct SendLaterTimes {
    pub morning_minute: u32,
    pub afternoon_minute: u32,
    pub evening_minute: u32,
}

impl Default for SendLaterTimes {
    fn default() -> Self {
        Self {
            morning_minute: 8 * 60,
            afternoon_minute: 13 * 60,
            evening_minute: 18 * 60,
        }
    }
}

impl SendLaterTimes {
    /// Whole hours within the day, morning before afternoon before evening.
    pub fn normalized(self) -> Self {
        let morning = self.morning_minute.min(21 * 60);
        let afternoon = self.afternoon_minute.clamp(morning + 60, 22 * 60);
        let evening = self.evening_minute.clamp(afternoon + 60, 23 * 60);
        Self {
            morning_minute: morning,
            afternoon_minute: afternoon,
            evening_minute: evening,
        }
    }
}

/// A blocking call that produces a secret or reports why it cannot.
pub type SecretFn = Arc<dyn Fn() -> Result<String, String> + Send + Sync>;

/// Ready-to-paste client configurations for a token: `(title, text)`.
pub type SnippetsFn = Arc<dyn Fn(&str) -> Vec<(String, String)> + Send + Sync>;

/// What Settings > Agents needs from the MCP server, supplied by whoever
/// owns the server (the integration layer). Every function may block and is
/// called on the background executor. Without hooks the page still edits
/// the `[mcp]` configuration and shows the audit trail from the store.
#[derive(Clone, Default)]
pub struct McpHooks {
    /// The bearer token (created on first use, kept in the Keychain).
    pub token: Option<SecretFn>,
    /// Replace the token; returns the new one.
    pub regenerate_token: Option<SecretFn>,
    /// Ready-to-paste client configuration: `(title, text)` for a token.
    pub snippets: Option<SnippetsFn>,
    /// Whether the server is listening.
    pub status: Option<Arc<dyn Fn() -> McpServerStatus + Send + Sync>>,
}

type ConfigListener = Rc<dyn Fn(&AppConfig, &mut App)>;

struct Prefs {
    density: Density,
    send_later: SendLaterTimes,
    listeners: Vec<ConfigListener>,
    mcp: McpHooks,
    file: Arc<ConfigFile>,
    _theme: Subscription,
}

/// What `config.toml` has of the changes made to the configuration.
#[derive(Default)]
struct ConfigFile {
    changes: AtomicU64,
    /// The last change that is saved.
    saved: Mutex<u64>,
}

impl ConfigFile {
    /// Save `config`, as it is after change `number`, unless a later one is
    /// saved.
    fn save(&self, number: u64, config: &AppConfig) -> rumomail_core::Result<()> {
        let mut saved = self.saved.lock();
        if *saved < number {
            config
                .save()
                .inspect_err(|error| tracing::warn!(%error, "could not save config.toml"))?;
            *saved = number;
        }
        Ok(())
    }
}

impl Global for Prefs {}

/// Set up the preferences global, apply the saved density. Idempotent.
pub fn install(cx: &mut App) {
    if cx.has_global::<Prefs>() {
        return;
    }
    // Switching the theme builds a fresh `Theme`; put the density back.
    let theme = cx.observe_global::<Theme>(|cx| {
        let density = density(cx);
        apply_density(density, cx);
    });
    cx.set_global(Prefs {
        density: Density::default(),
        send_later: SendLaterTimes::default(),
        listeners: Vec::new(),
        mcp: McpHooks::default(),
        file: Arc::default(),
        _theme: theme,
    });
    if !cx.has_global::<AppState>() {
        return;
    }
    // Start-up: apply prefetched settings synchronously so the first frame
    // already has the saved density with no extra DB query or second layout.
    if let Some(first) = crate::startup::take_prefs() {
        if let Some(value) = first.density {
            let density = Density::from_setting(&value);
            cx.global_mut::<Prefs>().density = density;
            apply_density(density, cx);
        }
        if let Some(json) = first.send_later
            && let Ok(times) = serde_json::from_str::<SendLaterTimes>(&json)
        {
            let times = times.normalized();
            cx.global_mut::<Prefs>().send_later = times;
            apply_send_later(times);
        }
        return;
    }
    let store = AppState::store(cx);
    cx.spawn(async move |cx| {
        let (density, send_later) = cx
            .background_spawn(async move {
                (
                    store.get_setting(DENSITY_KEY),
                    store.get_setting(SEND_LATER_KEY),
                )
            })
            .await;
        cx.update(|cx| {
            if let Ok(Some(value)) = density {
                let density = Density::from_setting(&value);
                cx.global_mut::<Prefs>().density = density;
                apply_density(density, cx);
            }
            if let Ok(Some(json)) = send_later
                && let Ok(times) = serde_json::from_str::<SendLaterTimes>(&json)
            {
                let times: SendLaterTimes = times;
                let times = times.normalized();
                cx.global_mut::<Prefs>().send_later = times;
                apply_send_later(times);
            }
        });
    })
    .detach();
}

fn apply_density(density: Density, cx: &mut App) {
    if !cx.has_global::<Theme>() {
        return;
    }
    let height = density.row_height();
    if Theme::get(cx).row_height != height {
        cx.global_mut::<Theme>().row_height = height;
        cx.refresh_windows();
    }
}

pub fn density(cx: &App) -> Density {
    cx.try_global::<Prefs>()
        .map(|prefs| prefs.density)
        .unwrap_or_default()
}

/// Change the list density everywhere and remember it.
pub fn set_density(density: Density, cx: &mut App) {
    install(cx);
    cx.global_mut::<Prefs>().density = density;
    apply_density(density, cx);
    let store = AppState::store(cx);
    cx.background_spawn(async move {
        if let Err(error) = store.set_setting(DENSITY_KEY, density.as_setting()) {
            tracing::warn!(%error, "could not save the density setting");
        }
    })
    .detach();
}

/// Hand the times to the composer's send-later picker.
fn apply_send_later(times: SendLaterTimes) {
    crate::ui::composer::schedule::set_day_parts(
        times.morning_minute,
        times.afternoon_minute,
        times.evening_minute,
    );
}

/// The times "send later" offers.
pub fn send_later(cx: &App) -> SendLaterTimes {
    cx.try_global::<Prefs>()
        .map(|prefs| prefs.send_later)
        .unwrap_or_default()
}

/// Change the send-later times and remember them.
pub fn set_send_later(times: SendLaterTimes, cx: &mut App) {
    install(cx);
    let times = times.normalized();
    cx.global_mut::<Prefs>().send_later = times;
    apply_send_later(times);
    let store = AppState::store(cx);
    cx.background_spawn(async move {
        let saved = serde_json::to_string(&times)
            .map_err(|e| rumomail_core::Error::Invalid(e.to_string()))
            .and_then(|json| store.set_setting(SEND_LATER_KEY, &json));
        if let Err(error) = saved {
            tracing::warn!(%error, "could not save the send-later times");
        }
    })
    .detach();
}

/// Be told (on the UI thread) whenever the configuration changes through
/// Settings or onboarding. This is where services that were built from the
/// old configuration are reconfigured.
pub fn on_config_changed(cx: &mut App, listener: impl Fn(&AppConfig, &mut App) + 'static) {
    install(cx);
    cx.global_mut::<Prefs>().listeners.push(Rc::new(listener));
}

/// Change the configuration, notify listeners and save `config.toml`
/// (mode 0600, atomically, off the UI thread). Returns false if nothing
/// changed. Demo mode keeps the change in memory only.
pub fn update_config(cx: &mut App, change: impl FnOnce(&mut AppConfig)) -> bool {
    install(cx);
    let config = {
        let state = cx.global_mut::<AppState>();
        let before = state.config.clone();
        change(&mut state.config);
        if state.config == before {
            return false;
        }
        state.config.clone()
    };
    let listeners = cx.global::<Prefs>().listeners.clone();
    for listener in listeners {
        listener(&config, cx);
    }
    if !config.demo {
        let file = cx.global::<Prefs>().file.clone();
        let number = file.changes.fetch_add(1, Ordering::SeqCst) + 1;
        cx.background_spawn(async move {
            // Said in the log; `saved` tries again.
            let _ = file.save(number, &config);
        })
        .detach();
    }
    cx.refresh_windows();
    true
}

/// Done when `config.toml` has every change made so far. Tries again what
/// could not be saved.
pub fn saved(cx: &App) -> Task<rumomail_core::Result<()>> {
    let config = AppState::get(cx).config.clone();
    let file = cx.try_global::<Prefs>().map(|prefs| prefs.file.clone());
    let Some(file) = file.filter(|_| !config.demo) else {
        return Task::ready(Ok(()));
    };
    let number = file.changes.load(Ordering::SeqCst);
    cx.background_spawn(async move { file.save(number, &config) })
}

pub fn set_mcp_hooks(hooks: McpHooks, cx: &mut App) {
    install(cx);
    cx.global_mut::<Prefs>().mcp = hooks;
}

pub fn mcp_hooks(cx: &App) -> McpHooks {
    cx.try_global::<Prefs>()
        .map(|prefs| prefs.mcp.clone())
        .unwrap_or_default()
}

/// Preset values offered for a numeric setting, with the current value
/// added (in order) when it is not one of them, so nothing set by hand in
/// `config.toml` is lost by opening Settings.
pub fn presets_with(current: u64, presets: &[u64]) -> (Vec<u64>, usize) {
    let mut values = presets.to_vec();
    if !values.contains(&current) {
        values.push(current);
        values.sort_unstable();
    }
    let selected = values.iter().position(|v| *v == current).unwrap_or(0);
    (values, selected)
}

/// `90` -> `1 min 30 s`, `0` -> the given word for "off".
pub fn describe_seconds(seconds: u64, zero: &str) -> String {
    match (seconds / 60, seconds % 60) {
        (0, 0) => zero.to_owned(),
        (0, s) => format!("{s} s"),
        (m, 0) => format!("{m} min"),
        (m, s) => format!("{m} min {s} s"),
    }
}

/// Minute of the day as `HH:MM`.
pub fn describe_minute(minute: u16) -> String {
    let minute = minute % 1440;
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn density_round_trips_and_defaults() {
        for density in Density::ALL {
            assert_eq!(Density::from_setting(density.as_setting()), density);
        }
        assert_eq!(Density::from_setting("nonsense"), Density::Comfortable);
        assert!(Density::Compact.row_height() < Density::Comfortable.row_height());
    }

    #[test]
    fn presets_keep_a_hand_edited_value() {
        assert_eq!(presets_with(30, &[15, 30, 60]), (vec![15, 30, 60], 1));
        assert_eq!(presets_with(45, &[15, 30, 60]), (vec![15, 30, 45, 60], 2));
    }

    #[test]
    fn durations_and_times_read_naturally() {
        assert_eq!(describe_seconds(0, "Off"), "Off");
        assert_eq!(describe_seconds(30, "Off"), "30 s");
        assert_eq!(describe_seconds(120, "Off"), "2 min");
        assert_eq!(describe_seconds(90, "Off"), "1 min 30 s");
        assert_eq!(describe_minute(1320), "22:00");
        assert_eq!(describe_minute(425), "07:05");
    }
}
