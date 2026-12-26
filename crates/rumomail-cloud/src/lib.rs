//! The optional rumomail.com account: signing in, and the same mail accounts,
//! settings, labels and channels on every computer.
//!
//! * [`engine`] decides what to send, what to take over and how two edits merge.
//! * [`device`] presents this computer's accounts, settings and labelling as items.
//! * [`client`] talks to rumomail.com.
//! * [`worker`] syncs in the background; [`worker::Cloud`] is what the app uses.
//!
//! Mail, app passwords and Google sign-ins never go there. An account that
//! arrives from another computer asks for its password once.

pub mod client;
pub mod device;
#[cfg(test)]
mod device_tests;
pub mod engine;
#[cfg(test)]
mod engine_tests;
mod merge;
pub mod settings;
pub mod worker;
