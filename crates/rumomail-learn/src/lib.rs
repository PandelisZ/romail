//! RumoMail learns from what the user does.
//!
//! * [`recorder`]: the local activity log's writer. The UI hands it small
//!   notes (`rumomail_core::learn::ActivityNote`); a worker thread enriches
//!   them from the mail cache (sender, list, subject, labels; never a body,
//!   never mail with a one-time code) and writes them in batches.
//! * [`heartbeat`]: the periodic learning turn (every 30 minutes within
//!   active hours, see [`schedule`]): consolidation into Markdown day notes
//!   ([`memory`]), derived "ignored" mail ([`ignored`]), deterministic
//!   pattern detectors ([`patterns`]), suggestions with dismissal memory
//!   ([`suggest`]), an optional Roder pass that can only propose ([`ai`]),
//!   and the nightly deep pass that promotes durable patterns into
//!   USER.md / MEMORY.md.
//! * [`rules`]: acting on a suggestion (unsubscribe, VIP, local filing
//!   rules), undo, and applying learned rules to new mail.
//! * [`feedback`]: "Tell RumoMail what you want instead": the user's typed
//!   answer to a suggestion, turned into one outcome from a closed set
//!   (Roder when available, else a small parser) and applied with Undo;
//!   a "keep them" becomes a lasting preference the heartbeat respects.
//!   Also instructions not tied to a suggestion ("always label mail from
//!   uber.com as Rides").
//! * [`existing`]: applying a new rule once to the matching mail the user
//!   already has, undone together with the rule.
//! * [`channels`]: sorting the Inbox into channels, a batch at a time.
//! * [`stats`]: how often each rule fired, and whether it is paused.
//! * [`fights`]: rules the user keeps reversing (the heartbeat asks to
//!   stop them, and pauses them meanwhile).

pub mod ai;
pub mod channels;
pub mod existing;
pub mod feedback;
pub mod fights;
pub mod heartbeat;
pub mod ignored;
pub mod memory;
pub mod memstore;
pub mod patterns;
pub mod recorder;
pub mod rules;
pub mod schedule;
pub mod stats;
pub mod suggest;

#[cfg(test)]
mod testutil;

pub use heartbeat::{BeatOptions, BeatOutcome, Heartbeat};
pub use memory::Memory;
pub use recorder::{ActivityRecorder, RecorderDeps};
