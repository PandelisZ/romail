//! # romail-ai
//!
//! Built-in AI through the local [Roder](https://roder.sh) CLI.
//!
//! Implements [`romail_core::ai::AiEngine`] as `RoderEngine`: each request
//! spawns a sandboxed `roder` process on a worker thread, streams its output
//! as [`romail_core::ai::AiEvent`]s and can be cancelled (the process is
//! killed). The trust model the engine must enforce is written down in
//! `romail_core::ai` and in `ARCHITECTURE.md` ("Security rules").
//!
//! ## Module layout (owner: ai agent)
//!
//! * [`locate`]  finding the `roder` binary (here)
//! * `process`   spawning with a scrubbed environment in an empty temp dir,
//!   non-bypass policy mode, reader threads, kill-on-cancel, timeout
//! * `protocol`  parsing Roder's JSONL event stream / app-server JSON-RPC
//! * `prompt`    prompt construction with delimited untrusted-data blocks
//! * `parse`     turning raw answers into `AiOutput` (draft, query, triage)
//! * `engine`    `RoderEngine: AiEngine`

pub mod locate;

pub use locate::find_roder;
