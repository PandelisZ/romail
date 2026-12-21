//! Canvas documents and the edit operations both the user (editor) and the
//! agent (`canvas_emit`) use. One code path applies them: [`apply_ops`].
//!
//! Ownership rules (enforced here, tested):
//! * the agent may **insert** anywhere (after an anchor or at the end) and
//!   **replace / remove only blocks it created in the same run**; it never
//!   edits or deletes the user's blocks, and never engine-only blocks;
//! * the user may do anything to any block except edit engine-only blocks
//!   (it may delete them);
//! * every applied batch bumps the document `version` by one.

use crate::blocks::{Block, BlockError, limits};
use crate::engine::RunId;
use rumomail_core::time::Timestamp;
use serde::{Deserialize, Serialize};

/// Document id: `brief-YYYY-MM-DD` for daily briefings, `page-<uuid>` for
/// pages the user creates.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DocId(pub String);

impl DocId {
    pub fn briefing(day: LocalDay) -> DocId {
        DocId(format!("brief-{day}"))
    }
    pub fn new_page() -> DocId {
        DocId(format!("page-{}", uuid::Uuid::new_v4().simple()))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for DocId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Block id, unique within a document. Engine-minted ids are `b_` + 12
/// random hex digits; an agent may propose its own short ids (`a-…`,
/// validated: 1..=40 chars of `[A-Za-z0-9_-]`) so it can refer back to a
/// block it emitted earlier in the run.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct BlockId(pub String);

impl BlockId {
    pub fn mint() -> BlockId {
        let raw = uuid::Uuid::new_v4().simple().to_string();
        BlockId(format!("b_{}", &raw[..12]))
    }
    pub fn is_valid(&self) -> bool {
        (1..=40).contains(&self.0.len())
            && self
                .0
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    }
}

/// A calendar day in the user's local time zone (`YYYY-MM-DD`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LocalDay {
    pub year: i32,
    pub month: u8,
    pub day: u8,
}

impl std::fmt::Display for LocalDay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

impl LocalDay {
    pub fn parse(text: &str) -> Option<LocalDay> {
        let mut parts = text.split('-');
        let year = parts.next()?.parse().ok()?;
        let month = parts.next()?.parse().ok()?;
        let day = parts.next()?.parse().ok()?;
        (parts.next().is_none() && (1..=12).contains(&month) && (1..=31).contains(&day))
            .then_some(LocalDay { year, month, day })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DocKind {
    /// The daily briefing for `day` (one per day; past days stay).
    Briefing { day: LocalDay },
    /// A page the user made ("Q3 follow-ups").
    Page,
}

/// Who wrote a block.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "by", rename_all = "snake_case")]
pub enum Origin {
    User,
    Agent {
        run: RunId,
    },
    /// Status and action-log blocks.
    Engine,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BlockNode {
    pub id: BlockId,
    pub block: Block,
    pub origin: Origin,
    pub updated_at: Timestamp,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CanvasDoc {
    pub id: DocId,
    pub kind: DocKind,
    pub title: String,
    pub blocks: Vec<BlockNode>,
    /// Bumped by every applied batch; the UI drops stale snapshots with it.
    pub version: u64,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    /// When an agent run last finished writing a briefing.
    pub generated_at: Option<Timestamp>,
}

impl CanvasDoc {
    pub fn new(id: DocId, kind: DocKind, title: impl Into<String>, now: Timestamp) -> CanvasDoc {
        CanvasDoc {
            id,
            kind,
            title: title.into(),
            blocks: Vec::new(),
            version: 0,
            created_at: now,
            updated_at: now,
            generated_at: None,
        }
    }
    pub fn index_of(&self, id: &BlockId) -> Option<usize> {
        self.blocks.iter().position(|n| &n.id == id)
    }
    pub fn block(&self, id: &BlockId) -> Option<&BlockNode> {
        self.blocks.iter().find(|n| &n.id == id)
    }
}

/// Where an insert goes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "at", rename_all = "snake_case")]
pub enum Position {
    End,
    Start,
    After { id: BlockId },
}

/// One edit.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum CanvasOp {
    /// Insert blocks in order at `position`. Missing or invalid ids are
    /// minted.
    Insert {
        position: Position,
        blocks: Vec<(Option<BlockId>, Block)>,
    },
    Replace {
        id: BlockId,
        block: Box<Block>,
    },
    Remove {
        id: BlockId,
    },
    /// Move a block after another (or to the start).
    Move {
        id: BlockId,
        position: Position,
    },
    /// Tick or untick a to-do (also allowed on agent blocks by the user).
    SetChecked {
        id: BlockId,
        checked: bool,
    },
    SetTitle {
        title: String,
    },
}

/// Who is applying a batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Author {
    User,
    Agent(RunId),
    Engine,
}

impl Author {
    fn origin(&self) -> Origin {
        match self {
            Author::User => Origin::User,
            Author::Agent(run) => Origin::Agent { run: run.clone() },
            Author::Engine => Origin::Engine,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum OpError {
    #[error(transparent)]
    Block(#[from] BlockError),
    #[error("no block {0}")]
    NoSuchBlock(String),
    #[error("block {0} belongs to the user or another run")]
    NotYours(String),
    #[error("the document is full")]
    Full,
    #[error("block id {0} is already used")]
    DuplicateId(String),
}

/// Apply a batch atomically: either every op applies or the document is
/// unchanged. Returns the ids of inserted blocks in order.
pub fn apply_ops(
    doc: &mut CanvasDoc,
    author: &Author,
    ops: &[CanvasOp],
    now: Timestamp,
) -> Result<Vec<BlockId>, OpError> {
    let mut work = doc.blocks.clone();
    let mut title = doc.title.clone();
    let mut inserted = Vec::new();
    let from_agent = matches!(author, Author::Agent(_));
    let may_edit = |node: &BlockNode| -> bool {
        match author {
            Author::User => !node.block.is_engine_only(),
            Author::Engine => true,
            Author::Agent(run) => {
                node.origin == Origin::Agent { run: run.clone() } && !node.block.is_engine_only()
            }
        }
    };
    let find = |work: &[BlockNode], id: &BlockId| -> Result<usize, OpError> {
        work.iter()
            .position(|n| &n.id == id)
            .ok_or_else(|| OpError::NoSuchBlock(id.0.clone()))
    };
    let insert_index = |work: &[BlockNode], position: &Position| -> Result<usize, OpError> {
        Ok(match position {
            Position::End => work.len(),
            Position::Start => 0,
            Position::After { id } => find(work, id)? + 1,
        })
    };
    for op in ops {
        match op {
            CanvasOp::Insert { position, blocks } => {
                let start = insert_index(&work, position)?;
                for (at, (id, block)) in (start..).zip(blocks) {
                    if !matches!(author, Author::Engine) {
                        block.validate(from_agent)?;
                    }
                    if work.len() >= limits::MAX_BLOCKS_PER_DOC {
                        return Err(OpError::Full);
                    }
                    let id = match id {
                        Some(id) if id.is_valid() => {
                            if work.iter().any(|n| &n.id == id) {
                                return Err(OpError::DuplicateId(id.0.clone()));
                            }
                            id.clone()
                        }
                        _ => BlockId::mint(),
                    };
                    work.insert(
                        at,
                        BlockNode {
                            id: id.clone(),
                            block: block.clone(),
                            origin: author.origin(),
                            updated_at: now,
                        },
                    );
                    inserted.push(id);
                }
            }
            CanvasOp::Replace { id, block } => {
                let i = find(&work, id)?;
                if !may_edit(&work[i]) {
                    return Err(OpError::NotYours(id.0.clone()));
                }
                if !matches!(author, Author::Engine) {
                    block.validate(from_agent)?;
                }
                work[i].block = (**block).clone();
                work[i].updated_at = now;
            }
            CanvasOp::Remove { id } => {
                let i = find(&work, id)?;
                let allowed = match author {
                    // The user may delete anything, status blocks included.
                    Author::User | Author::Engine => true,
                    Author::Agent(_) => may_edit(&work[i]),
                };
                if !allowed {
                    return Err(OpError::NotYours(id.0.clone()));
                }
                work.remove(i);
            }
            CanvasOp::Move { id, position } => {
                let i = find(&work, id)?;
                if from_agent && !may_edit(&work[i]) {
                    return Err(OpError::NotYours(id.0.clone()));
                }
                let node = work.remove(i);
                let at = insert_index(&work, position)?;
                work.insert(at, node);
            }
            CanvasOp::SetChecked { id, checked } => {
                let i = find(&work, id)?;
                if from_agent && !may_edit(&work[i]) {
                    return Err(OpError::NotYours(id.0.clone()));
                }
                match &mut work[i].block {
                    Block::Todo { checked: c, .. } => *c = *checked,
                    _ => return Err(OpError::Block(BlockError::Invalid("to-do"))),
                }
                work[i].updated_at = now;
            }
            CanvasOp::SetTitle { title: t } => {
                if from_agent && matches!(doc.kind, DocKind::Page) {
                    return Err(OpError::NotYours("title".into()));
                }
                if t.chars().count() > 200 {
                    return Err(OpError::Block(BlockError::TooLong("title")));
                }
                title = t.clone();
            }
        }
    }
    doc.blocks = work;
    doc.title = title;
    doc.version += 1;
    doc.updated_at = now;
    Ok(inserted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocks::Span;

    fn para(text: &str) -> Block {
        Block::Paragraph {
            text: vec![Span::plain(text)],
        }
    }

    fn doc() -> CanvasDoc {
        CanvasDoc::new(
            DocId::briefing(LocalDay {
                year: 2026,
                month: 12,
                day: 19,
            }),
            DocKind::Briefing {
                day: LocalDay::parse("2026-12-19").unwrap(),
            },
            "Saturday",
            Timestamp(0),
        )
    }

    #[test]
    fn agents_insert_anywhere_but_edit_only_their_own_blocks() {
        let mut d = doc();
        assert_eq!(d.id.as_str(), "brief-2026-12-19");
        let user = apply_ops(
            &mut d,
            &Author::User,
            &[CanvasOp::Insert {
                position: Position::End,
                blocks: vec![(None, para("my note"))],
            }],
            Timestamp(1),
        )
        .unwrap();
        let run = Author::Agent(RunId("r1".into()));
        let mine = apply_ops(
            &mut d,
            &run,
            &[CanvasOp::Insert {
                position: Position::After {
                    id: user[0].clone(),
                },
                blocks: vec![(Some(BlockId("a-summary".into())), para("summary"))],
            }],
            Timestamp(2),
        )
        .unwrap();
        assert_eq!(mine, vec![BlockId("a-summary".into())]);
        assert_eq!(d.version, 2);
        // Own block: replace works. User block: refused, and atomically.
        let before = d.clone();
        let err = apply_ops(
            &mut d,
            &run,
            &[
                CanvasOp::Replace {
                    id: mine[0].clone(),
                    block: Box::new(para("better summary")),
                },
                CanvasOp::Remove {
                    id: user[0].clone(),
                },
            ],
            Timestamp(3),
        )
        .unwrap_err();
        assert!(matches!(err, OpError::NotYours(_)));
        assert_eq!(d, before, "a refused batch changes nothing");
        // Another run cannot touch the first run's block either.
        let other = Author::Agent(RunId("r2".into()));
        assert!(
            apply_ops(
                &mut d,
                &other,
                &[CanvasOp::Remove {
                    id: mine[0].clone()
                }],
                Timestamp(4)
            )
            .is_err()
        );
        // The user can delete anything.
        apply_ops(
            &mut d,
            &Author::User,
            &[CanvasOp::Remove {
                id: mine[0].clone(),
            }],
            Timestamp(5),
        )
        .unwrap();
        assert_eq!(d.blocks.len(), 1);
    }

    #[test]
    fn engine_only_blocks_and_ids() {
        let mut d = doc();
        let status = Block::AgentStatus {
            run: RunId("r1".into()),
            state: crate::blocks::AgentState::Thinking,
            detail: String::new(),
        };
        let run = Author::Agent(RunId("r1".into()));
        assert!(
            apply_ops(
                &mut d,
                &run,
                &[CanvasOp::Insert {
                    position: Position::End,
                    blocks: vec![(None, status.clone())],
                }],
                Timestamp(1)
            )
            .is_err()
        );
        let ids = apply_ops(
            &mut d,
            &Author::Engine,
            &[CanvasOp::Insert {
                position: Position::Start,
                blocks: vec![(Some(BlockId("bad id!".into())), status)],
            }],
            Timestamp(1),
        )
        .unwrap();
        assert!(
            ids[0].0.starts_with("b_") && ids[0].is_valid(),
            "invalid ids are re-minted"
        );
        assert!(
            apply_ops(
                &mut d,
                &Author::User,
                &[CanvasOp::Replace {
                    id: ids[0].clone(),
                    block: Box::new(para("x"))
                }],
                Timestamp(2)
            )
            .is_err(),
            "the user cannot edit a status block"
        );
    }
}
