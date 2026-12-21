//! The actions log: everything the canvas agent did, with undo handles.
//!
//! Guardrail (CANVAS.md, verbatim in `rumomail_core::canvas::GUARDRAILS[2]`):
//! everything the agent did is listed in an "actions taken" block in the
//! canvas with one-key undo where an undo exists, and recorded in the audit
//! trail (commands with their output).
//!
//! * Mail tool calls arrive from `rumomail-mcp` as
//!   [`rumomail_core::canvas::CanvasMailAction`] (they are also in the MCP
//!   audit trail, client "RumoMail Canvas").
//! * Shell / file tool calls are read from Roder's app-server stream
//!   (`item/started` + `item/completed` of `toolExecution` items): command,
//!   working directory, exit status, output (capped at
//!   `limits::MAX_COMMAND_OUTPUT_BYTES`, flagged when cut), duration.
//! * Each entry is stored in the `actions` table and mirrored into the run's
//!   `ActionLog` block. Undo = apply `undo` through `MailService::apply` (or
//!   delete the created draft); shell commands have no undo.

use rumomail_core::canvas::CanvasMailAction;
use rumomail_core::time::Timestamp;
use serde::{Deserialize, Serialize};

/// Row id in the `actions` table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ActionId(pub i64);

/// The kind, as shown (icon) in the action log block.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKindTag {
    Mail,
    Draft,
    Shell,
    File,
}

/// A recorded action with everything needed to show, audit and undo it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActionRecord {
    Mail(CanvasMailAction),
    Shell {
        command: String,
        cwd: String,
        exit_code: Option<i32>,
        /// stdout and stderr interleaved as Roder reports them; capped.
        output: String,
        output_truncated: bool,
        duration_ms: u64,
    },
    /// A file the agent wrote or patched (path relative to the workspace
    /// when inside it, else absolute).
    File {
        path: String,
        summary: String,
    },
}

impl ActionRecord {
    pub fn tag(&self) -> ActionKindTag {
        match self {
            ActionRecord::Mail(m) if m.draft.is_some() => ActionKindTag::Draft,
            ActionRecord::Mail(_) => ActionKindTag::Mail,
            ActionRecord::Shell { .. } => ActionKindTag::Shell,
            ActionRecord::File { .. } => ActionKindTag::File,
        }
    }

    /// Whether one-key undo exists.
    pub fn undoable(&self) -> bool {
        match self {
            ActionRecord::Mail(m) => m.ok && (!m.undo.is_empty() || m.draft.is_some()),
            ActionRecord::Shell { .. } | ActionRecord::File { .. } => false,
        }
    }

    /// Cut command output to the cap on a character boundary.
    pub fn cap_output(output: &str) -> (String, bool) {
        let max = crate::blocks::limits::MAX_COMMAND_OUTPUT_BYTES;
        if output.len() <= max {
            return (output.to_owned(), false);
        }
        let mut end = max;
        while !output.is_char_boundary(end) {
            end -= 1;
        }
        (output[..end].to_owned(), true)
    }
}

/// One stored entry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoredAction {
    pub id: ActionId,
    pub run: crate::engine::RunId,
    pub doc: crate::doc::DocId,
    pub at: Timestamp,
    pub record: ActionRecord,
    pub undone_at: Option<Timestamp>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undo_exists_only_for_reversible_successful_mail_actions() {
        let mail = |ok: bool, undo: bool| {
            ActionRecord::Mail(CanvasMailAction {
                tool: "archive".into(),
                account: None,
                summary: "Archived 1 conversation".into(),
                threads: vec![],
                undo: if undo {
                    vec![rumomail_core::mutation::MailAction::Unarchive { threads: vec![] }]
                } else {
                    vec![]
                },
                draft: None,
                ok,
                error: None,
            })
        };
        assert!(mail(true, true).undoable());
        assert!(!mail(false, true).undoable());
        assert!(!mail(true, false).undoable());
        let shell = ActionRecord::Shell {
            command: "ls".into(),
            cwd: ".".into(),
            exit_code: Some(0),
            output: String::new(),
            output_truncated: false,
            duration_ms: 3,
        };
        assert!(!shell.undoable());
        assert_eq!(shell.tag(), ActionKindTag::Shell);
        let (cut, truncated) = ActionRecord::cap_output(&"é".repeat(20_000));
        assert!(truncated && cut.len() <= crate::blocks::limits::MAX_COMMAND_OUTPUT_BYTES);
    }
}
