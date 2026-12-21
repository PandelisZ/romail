//! The `canvas_*` tools the agent uses to write into the canvas, served by
//! RumoMail's MCP server to canvas principals only
//! (`rumomail_core::canvas::CanvasToolHost`).
//!
//! **How the agent emits blocks**: only through `canvas_emit` (typed JSON,
//! validated against [`crate::blocks`]); never raw HTML, never Markdown that
//! RumoMail would have to trust. The final assistant message of a run is not
//! shown as prose: if a run ends without emitting anything, its final text is
//! converted with [`crate::markdown::to_blocks`] (headings, lists, code,
//! paragraphs; no HTML, no images) as a fallback.
//!
//! | Tool | Arguments | Result |
//! |---|---|---|
//! | `canvas_emit` | `{ "ops": [AgentOp, …] }` (≤ 50 ops, ≤ 200 blocks per call) | `{ "ids": [block ids inserted], "version": n }` |
//! | `canvas_status` | `{ "step": "Reading 42 conversations" }` (≤ 120 chars) | `{}` |
//! | `canvas_context` | `{}` | the document outline (block ids, kinds, first 120 chars), the anchor of an ask, `last_seen_at`, local date/time and time zone |

use crate::blocks::Block;
use crate::doc::{BlockId, CanvasOp, Position};
use rumomail_core::canvas::CanvasToolSpec;
use rumomail_core::{Error, Result};
use serde::Deserialize;

pub const CANVAS_EMIT: &str = "canvas_emit";
pub const CANVAS_STATUS: &str = "canvas_status";
pub const CANVAS_CONTEXT: &str = "canvas_context";

/// Caps on one `canvas_emit` call.
pub const MAX_OPS_PER_CALL: usize = 50;
pub const MAX_BLOCKS_PER_CALL: usize = 200;

/// One block with an optional agent-chosen id (so it can replace it later).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentBlock {
    #[serde(default)]
    pub id: Option<String>,
    pub block: Block,
}

/// The agent's edit vocabulary (a friendlier JSON than [`CanvasOp`]).
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum AgentOp {
    /// Add blocks at the end of the run's region (after the ask, or at the
    /// end of a briefing).
    Append { blocks: Vec<AgentBlock> },
    /// Add blocks after a block (any block, including the user's).
    InsertAfter {
        anchor: String,
        blocks: Vec<AgentBlock>,
    },
    /// Replace a block this run emitted.
    Replace { id: String, block: Box<Block> },
    /// Remove a block this run emitted.
    Remove { id: String },
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmitArgs {
    pub ops: Vec<AgentOp>,
}

/// Parse and cap-check `canvas_emit` arguments (untrusted model output).
pub fn parse_emit(args: serde_json::Value) -> Result<EmitArgs> {
    let args: EmitArgs =
        serde_json::from_value(args).map_err(|e| Error::invalid(format!("canvas_emit: {e}")))?;
    if args.ops.len() > MAX_OPS_PER_CALL {
        return Err(Error::invalid("canvas_emit: too many ops in one call"));
    }
    let total: usize = args
        .ops
        .iter()
        .map(|op| match op {
            AgentOp::Append { blocks } | AgentOp::InsertAfter { blocks, .. } => blocks.len(),
            AgentOp::Replace { .. } | AgentOp::Remove { .. } => 1,
        })
        .sum();
    if total > MAX_BLOCKS_PER_CALL {
        return Err(Error::invalid("canvas_emit: too many blocks in one call"));
    }
    Ok(args)
}

/// One agent op as a document op. `append_after` is where `Append` goes
/// (the run's last appended block, its status block, or `None` = end of
/// document). The engine converts ops one at a time and moves
/// `append_after` after each append, so consecutive appends keep their
/// order. Ownership and block validation happen in [`crate::doc::apply_ops`]
/// with `Author::Agent(run)`.
pub fn op_to_canvas(op: AgentOp, append_after: Option<&BlockId>) -> CanvasOp {
    let blocks = |blocks: Vec<AgentBlock>| -> Vec<(Option<BlockId>, Block)> {
        blocks
            .into_iter()
            .map(|b| (b.id.map(BlockId), b.block))
            .collect()
    };
    match op {
        AgentOp::Append { blocks: b } => CanvasOp::Insert {
            position: match append_after {
                Some(id) => Position::After { id: id.clone() },
                None => Position::End,
            },
            blocks: blocks(b),
        },
        AgentOp::InsertAfter { anchor, blocks: b } => CanvasOp::Insert {
            position: Position::After {
                id: BlockId(anchor),
            },
            blocks: blocks(b),
        },
        AgentOp::Replace { id, block } => CanvasOp::Replace {
            id: BlockId(id),
            block,
        },
        AgentOp::Remove { id } => CanvasOp::Remove { id: BlockId(id) },
    }
}

/// Turn `canvas_emit` arguments into document ops, all appends at
/// `append_after` (tests and simple hosts; the engine uses [`parse_emit`]
/// and [`op_to_canvas`] to keep consecutive appends in order).
pub fn emit_ops(args: serde_json::Value, append_after: Option<&BlockId>) -> Result<Vec<CanvasOp>> {
    let args = parse_emit(args)?;
    Ok(args
        .ops
        .into_iter()
        .map(|op| op_to_canvas(op, append_after))
        .collect())
}

/// The tool list given to canvas principals. Schemas are deliberately
/// compact; the block vocabulary is described in the standing instructions
/// (`crate::agent::prompt`) with an example of each block.
pub fn specs() -> Vec<CanvasToolSpec> {
    vec![
        CanvasToolSpec {
            name: CANVAS_EMIT.into(),
            description: "Write blocks into the canvas the user is looking at. The only way to show anything to the user. Ops: append, insert_after, replace (your own blocks only), remove (your own blocks only).".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["ops"],
                "properties": {
                    "ops": {
                        "type": "array",
                        "maxItems": MAX_OPS_PER_CALL,
                        "items": {
                            "type": "object",
                            "required": ["op"],
                            "properties": {
                                "op": { "enum": ["append", "insert_after", "replace", "remove"] },
                                "anchor": { "type": "string" },
                                "id": { "type": "string" },
                                "block": { "type": "object", "required": ["type"] },
                                "blocks": {
                                    "type": "array",
                                    "items": {
                                        "type": "object",
                                        "required": ["block"],
                                        "properties": {
                                            "id": { "type": "string", "maxLength": 40 },
                                            "block": { "type": "object", "required": ["type"] }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }),
        },
        CanvasToolSpec {
            name: CANVAS_STATUS.into(),
            description: "Tell the user what you are doing right now (one short line).".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["step"],
                "properties": { "step": { "type": "string", "maxLength": 120 } }
            }),
        },
        CanvasToolSpec {
            name: CANVAS_CONTEXT.into(),
            description: "The canvas outline (block ids and kinds), where your answer goes, when the user last looked, and the local date and time.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {}
            }),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emit_args_map_to_ops_and_are_strict() {
        let ops = emit_ops(
            serde_json::json!({ "ops": [
                { "op": "append", "blocks": [
                    { "id": "a-head", "block": { "type": "heading", "level": 2, "text": [{ "text": "Today" }] } },
                    { "block": { "type": "divider" } }
                ]},
                { "op": "replace", "id": "a-head", "block": { "type": "heading", "level": 2, "text": [{ "text": "Today, 3 need you" }] } },
                { "op": "remove", "id": "a-old" }
            ]}),
            Some(&BlockId("ask-1".into())),
        )
        .unwrap();
        assert_eq!(ops.len(), 3);
        assert!(matches!(
            &ops[0],
            CanvasOp::Insert { position: Position::After { id }, blocks } if id.0 == "ask-1" && blocks.len() == 2
        ));
        // Unknown fields, unknown ops and raw HTML-ish blocks are refused.
        for bad in [
            serde_json::json!({ "ops": [{ "op": "append", "blocks": [], "html": "<b>x</b>" }] }),
            serde_json::json!({ "ops": [{ "op": "rewrite_everything" }] }),
            serde_json::json!({ "ops": [{ "op": "append", "blocks": [{ "block": { "type": "html", "html": "<script>" } }] }] }),
        ] {
            assert!(emit_ops(bad, None).is_err());
        }
        let many: Vec<_> = (0..=MAX_OPS_PER_CALL)
            .map(|_| serde_json::json!({ "op": "remove", "id": "x" }))
            .collect();
        assert!(emit_ops(serde_json::json!({ "ops": many }), None).is_err());
        let names: Vec<String> = specs().into_iter().map(|s| s.name).collect();
        assert_eq!(names, [CANVAS_EMIT, CANVAS_STATUS, CANVAS_CONTEXT]);
        // The outline quotes mail subjects: rumomail-mcp fences this result.
        assert!(rumomail_core::canvas::CANVAS_UNTRUSTED_RESULT_TOOLS.contains(&CANVAS_CONTEXT));
    }
}
