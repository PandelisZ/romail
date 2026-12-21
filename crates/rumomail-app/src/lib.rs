//! # rumomail-app
//!
//! The GPUI application. File ownership for parallel work is listed in
//! `ARCHITECTURE.md` ("rumomail-app module ownership"); keep to your files and
//! talk to other panes through the actions in [`keymap`] and the shared
//! state documented there.
//!
//! Threading rule (see `ARCHITECTURE.md`, "Threading model"): views never
//! call the store, the mail service or the AI engine directly from `render`
//! or from an action handler. They `cx.background_spawn` the blocking call
//! and apply the result in a foreground `cx.spawn`.

pub mod app;
pub mod brand;
pub mod demo;
pub mod format;
pub mod integration;
pub mod keymap;
pub mod persist;
pub mod startup;
pub mod state;
pub mod theme;
pub mod ui;
pub mod updates;
