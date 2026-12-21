//! Canvas engine: the AI-native canvas of `docs/CANVAS.md`.
//!
//! Owner: **canvas-engine** (`crates/rumomail-canvas/**`). The UI
//! (`crates/rumomail-app/src/ui/canvas/**`, owner canvas-ui) depends only on
//! the [`Canvas`] trait, the block model ([`blocks`]) and the document /
//! op types ([`doc`]); it never talks to Roder or SQLite itself.
//!
//! The build contract is `docs/CANVAS.md`, section "Build contract"; the
//! guardrails are `rumomail_core::canvas::GUARDRAILS` (verbatim from
//! CANVAS.md, checked by a test here).
//!
//! Modules: the block model ([`blocks`]), documents and ops ([`doc`]), the
//! SQLite store ([`store`]), the agent runtime over Roder's app-server
//! ([`agent::roder`]) with the prompt framing ([`agent::prompt`]) and the
//! bounded briefing context ([`agent::context`]), the engine with its tool
//! host, actions log, undo and schedule ([`engine`]), the briefing helpers
//! that need no model ([`briefing`]), workspaces ([`workspace`]), the
//! Markdown fallback ([`markdown`]) and [`fake::FakeCanvas`] for UI tests.
//!
//! Tests: unit tests in each module; `tests/engine.rs` and
//! `tests/injection.rs` run the engine against a scripted fake Roder
//! app-server and a test MCP server; `tests/live_roder.rs` is the gated
//! smoke test against the real Roder (`RUMOMAIL_LIVE_RODER=1`).

pub mod actions;
pub mod agent;
pub mod blocks;
pub mod briefing;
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
pub use engine::{Canvas, CanvasEngine, CanvasEvent, PersonalFn, RunId, RunKind, RunState};

#[cfg(test)]
mod tests {
    /// The guardrails in code are CANVAS.md's, word for word.
    #[test]
    fn guardrails_match_canvas_md() {
        let doc = include_str!("../../../docs/CANVAS.md");
        let flat = doc.split_whitespace().collect::<Vec<_>>().join(" ");
        for rule in rumomail_core::canvas::GUARDRAILS {
            let rule = rule.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(flat.contains(&rule), "CANVAS.md lost guardrail: {rule}");
        }
    }
}
