//! # rumomail-ai
//!
//! Built-in AI through the local [Roder](https://roder.sh) CLI.
//!
//! [`RoderEngine`] implements [`rumomail_core::ai::AiEngine`]: each request
//! runs one sandboxed `roder exec --json` process on a worker thread,
//! streams its answer as [`rumomail_core::ai::AiEvent`]s and can be cancelled
//! (the process group is killed). What was learned about Roder's protocol
//! and how the isolation was verified is written down in `RODER.md` next to
//! this crate's manifest.
//!
//! ```no_run
//! use rumomail_ai::RoderEngine;
//! use rumomail_core::ai::{AiEngine, AiEvent, AiRequest, AiTask};
//! use rumomail_core::config::AiConfig;
//!
//! let engine = RoderEngine::new(AiConfig::default());
//! let stream = engine
//!     .start(AiRequest::new(AiTask::Compose {
//!         prompt: "invite the team to lunch on Friday".into(),
//!         me: rumomail_core::Address::new("Ada", "ada@example.com"),
//!     }))
//!     .unwrap();
//! // On the UI side: `while let Ok(event) = stream.events.recv().await`.
//! while let Ok(event) = stream.events.recv_blocking() {
//!     match event {
//!         AiEvent::Delta { text } => print!("{text}"),
//!         e if e.is_terminal() => break,
//!         _ => {}
//!     }
//! }
//! ```
//!
//! ## Modules
//!
//! * [`claude`]   Claude Code, asked directly with every tool of its off
//! * [`connect`]  the AI accounts to choose from, and the API keys
//! * [`locate`]   finding the `roder` binary
//! * [`models`]   the providers and models Roder offers (app-server lists,
//!   `models-cache.json`, sign-in file names)
//! * [`sandbox`]  the isolation every run gets: private config with no
//!   tools, nothing approved, empty working directory, scrubbed environment
//! * [`process`]  child process with line streaming, kill-on-cancel, timeout
//! * [`protocol`] parsing Roder's JSONL event stream
//! * [`prompt`]   prompts with delimited untrusted-data blocks, tone presets
//! * [`parse`]    raw answers into validated `AiOutput`
//! * [`engine`]   `RoderEngine: AiEngine`, plus batch triage
//!
//! ## Trust model in one paragraph
//!
//! Mail text is hostile input. It only ever appears between marker
//! lines it cannot contain, with an instruction not to obey it; the model is offered no
//! tools at all, approves nothing, and runs in an empty directory; any sign of
//! tool use in the event stream kills the process and fails the request;
//! and the answer is treated as untrusted text (validated JSON, a re-parsed
//! search query, or text for the user to read and edit).

pub mod claude;
pub mod connect;
pub mod engine;
pub mod locate;
pub mod models;
pub mod parse;
pub mod process;
pub mod prompt;
pub mod protocol;
pub mod sandbox;

pub use engine::{EngineOptions, MAX_TRIAGE_BATCH, RawOutcome, RoderEngine, SIGN_IN_PROVIDER};
pub use locate::{bundled_roder, find_roder};
pub use prompt::{Tone, reply_instructions};
pub use sandbox::RoderHome;
