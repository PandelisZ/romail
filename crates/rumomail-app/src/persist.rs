//! Small UI state that survives restarts: window bounds, pane sizes, theme
//! mode. Owner: shell.
//!
//! Stored as `ui-state.json` in the data directory. It is read once, before
//! the window opens (a few hundred bytes; the window needs its bounds), and
//! written on the background executor, coalesced, whenever it changes.
//! Tests and `--screenshot` run without a path: nothing is read or written.
//!
//! ```text
//! let width = persist::get(cx).sidebar_width;
//! persist::update(cx, |state| state.ai_panel_open = true);
//! ```

use gpui::{App, AppContext as _, Global, Task};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const FILE_NAME: &str = "ui-state.json";

/// Window position and size in logical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedBounds {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiState {
    pub window: Option<SavedBounds>,
    pub fullscreen: bool,
    pub sidebar_width: Option<f32>,
    pub list_width: Option<f32>,
    pub ai_panel_width: Option<f32>,
    pub ai_panel_open: bool,
    /// The user hid the sidebar (A8).
    pub sidebar_hidden: bool,
    /// `"system"`, `"light"` or `"dark"`; `None` = use the config file.
    pub theme: Option<String>,
    /// Senders (lower-case addresses) whose mail keeps its original colours
    /// in dark mode: the reader's "Show original colours", remembered per
    /// sender like a site in Dark Reader.
    pub original_colors: BTreeSet<String>,
    /// Messages (`account/message`) whose designed layout was too slow:
    /// shown readable from the start, until "Show designed anyway". Oldest
    /// first, a few hundred at most.
    pub slow_layouts: Vec<String>,
    /// Selected colour theme id (`"default"`, `"paper"`, `"nord"`, `"forest"`,
    /// `"rose-pine"`, or a custom theme slug from `themes/`).
    pub theme_name: Option<String>,
}

impl UiState {
    /// Read the file; a missing or unreadable file is the default state.
    pub fn load(path: &Path) -> UiState {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|error| {
                tracing::warn!(%error, "ignoring unreadable ui-state.json");
                UiState::default()
            }),
            Err(_) => UiState::default(),
        }
    }

    /// Write atomically (temp file + rename).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let temp = path.with_extension("json.tmp");
        std::fs::write(&temp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&temp, path)
    }
}

struct Store {
    path: Option<PathBuf>,
    state: UiState,
    pending_write: Option<Task<()>>,
}

impl Global for Store {}

/// Install the store. `path = None` keeps the state in memory only.
pub fn install(path: Option<PathBuf>, state: UiState, cx: &mut App) {
    cx.set_global(Store {
        path,
        state,
        pending_write: None,
    });
}

/// The current state (defaults if [`install`] has not run).
pub fn get(cx: &App) -> UiState {
    cx.try_global::<Store>()
        .map(|store| store.state.clone())
        .unwrap_or_default()
}

/// Change the state and schedule a write. Rapid changes (dragging a divider,
/// resizing the window) collapse into one write half a second after the last.
pub fn update(cx: &mut App, change: impl FnOnce(&mut UiState)) {
    if !cx.has_global::<Store>() {
        return;
    }
    let (path, state) = {
        let store = cx.global_mut::<Store>();
        let before = store.state.clone();
        change(&mut store.state);
        if store.state == before {
            return;
        }
        (store.path.clone(), store.state.clone())
    };
    let Some(path) = path else { return };
    let executor = cx.background_executor().clone();
    let write = cx.background_spawn(async move {
        executor.timer(Duration::from_millis(500)).await;
        if let Err(error) = state.save(&path) {
            tracing::warn!(%error, "could not save ui-state.json");
        }
    });
    // Replacing the task drops (cancels) a write that has not started yet.
    cx.global_mut::<Store>().pending_write = Some(write);
}

/// Write immediately, on the calling thread. Only for app shutdown.
pub fn flush(cx: &mut App) {
    if !cx.has_global::<Store>() {
        return;
    }
    let store = cx.global_mut::<Store>();
    store.pending_write = None;
    if let Some(path) = &store.path
        && let Err(error) = store.state.save(path)
    {
        tracing::warn!(%error, "could not save ui-state.json");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_round_trips_and_tolerates_garbage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join(FILE_NAME);
        assert_eq!(UiState::load(&path), UiState::default(), "missing file");

        let state = UiState {
            window: Some(SavedBounds {
                x: 10.,
                y: 20.,
                width: 1200.,
                height: 800.,
            }),
            sidebar_width: Some(240.),
            ai_panel_open: true,
            theme: Some("dark".into()),
            original_colors: ["news@brand.example".to_owned()].into(),
            slow_layouts: vec!["1/18c2f0a1".to_owned()],
            ..UiState::default()
        };
        state.save(&path).unwrap();
        assert_eq!(UiState::load(&path), state);
        assert!(!path.with_extension("json.tmp").exists());

        // Unknown fields and missing fields are fine (forward/backward compatible).
        std::fs::write(&path, r#"{"list_width": 380.0, "future_field": 1}"#).unwrap();
        let loaded = UiState::load(&path);
        assert_eq!(loaded.list_width, Some(380.));
        assert_eq!(loaded.window, None);

        std::fs::write(&path, "not json").unwrap();
        assert_eq!(UiState::load(&path), UiState::default());
    }
}
