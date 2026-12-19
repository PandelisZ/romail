//! Canvas engine: the AI-native canvas of `docs/CANVAS.md`.
//!
//! Owner: **canvas-engine** (`crates/romail-canvas/**`). The UI
//! (`crates/romail-app/src/ui/canvas/**`, owner canvas-ui) depends only on
//! the [`Canvas`] trait, the block model ([`blocks`]) and the document /
//! op types ([`doc`]); it never talks to Roder or SQLite itself.
//!
//! The build contract is `docs/CANVAS.md`, section "Build contract"; the
//! guardrails are `romail_core::canvas::GUARDRAILS` (verbatim from
//! CANVAS.md, checked by a test here).
//!
//! Status: block model, op application, memory store, schedule, workspace
//! paths, markdown fallback, tool argument mapping, prompt fencing and
//! [`fake::FakeCanvas`] are real and tested. STUB (canvas-engine): the SQLite
//! store, the Roder app-server runtime, the tool host and the engine's run
//! loop (they answer `Error::unimplemented`, never panic).

pub mod actions;
pub mod agent;
pub mod blocks;
pub mod doc;
pub mod engine;
pub mod fake;
pub mod markdown;
pub mod schedule;
pub mod store;
pub mod tools;
pub mod workspace;

pub use blocks::{Block, Inline, MailRef, Span};
pub use doc::{BlockId, CanvasDoc, CanvasOp, DocId, LocalDay};
pub use engine::{Canvas, CanvasEngine, CanvasEvent, RunId, RunKind, RunState};

#[cfg(test)]
mod tests {
    /// The guardrails in code are CANVAS.md's, word for word.
    #[test]
    fn guardrails_match_canvas_md() {
        let doc = include_str!("../../../docs/CANVAS.md");
        let flat = doc.split_whitespace().collect::<Vec<_>>().join(" ");
        for rule in romail_core::canvas::GUARDRAILS {
            let rule = rule.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(flat.contains(&rule), "CANVAS.md lost guardrail: {rule}");
        }
    }
}
