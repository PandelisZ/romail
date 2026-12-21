//! `FakeCanvas`: a complete in-memory [`Canvas`] with a scripted agent, for
//! canvas-ui's `#[gpui::test]` view tests and for `--demo` until the real
//! engine is wired. Not a stub: documents, user ops, runs, the actions log
//! and undo all work; the "agent" answers each run with fixed blocks
//! synchronously (and can be told to fail or to hang until cancelled).
//! It can also take scripted mail actions ([`Script::Act`]): applied
//! through a mail service when one is set ([`FakeCanvas::set_mail_service`])
//! and listed in an "actions taken" block, with undo, as the real engine
//! does; and a [`Responder`] can pick the script from what was asked.

use crate::actions::{ActionId, ActionRecord, StoredAction};
use crate::blocks::{ActionEntry, AgentState, Block, MailRef, Span};
use crate::doc::{
    Author, BlockId, CanvasDoc, CanvasOp, DocId, DocKind, LocalDay, Origin, Position, apply_ops,
};
use crate::engine::{Canvas, CanvasEvent, DocSummary, RunId, RunInfo, RunKind, RunState};
use crate::store::{CanvasStore, MemoryCanvasStore};
use parking_lot::Mutex;
use rumomail_core::canvas::{CanvasConfig, CanvasPrincipal, CanvasToolHost};
use rumomail_core::ids::DraftId;
use rumomail_core::mutation::MailAction;
use rumomail_core::service::MailService;
use rumomail_core::time::Timestamp;
use rumomail_core::{Error, Result};
use std::sync::Arc;

/// How the scripted agent behaves.
#[derive(Clone, Debug, PartialEq)]
pub enum Script {
    /// Answer with these blocks and finish.
    Answer(Vec<Block>),
    /// Answer with these blocks and take these mail actions (listed in an
    /// "actions taken" block after the answer), then finish.
    Act(Vec<Block>, Vec<ScriptedAction>),
    /// Fail with this message.
    Fail(String),
    /// Stay running until `cancel_run`.
    Hang,
}

/// A mail action the scripted agent takes: `apply` goes through the mail
/// service (when one is set), `record` is what the actions log keeps
/// (with its undo).
#[derive(Clone, Debug, PartialEq)]
pub struct ScriptedAction {
    pub apply: Vec<MailAction>,
    pub record: ActionRecord,
}

/// Picks the script for an ask from the user's words (`None`: the default
/// script). Runs on the caller's thread inside `start_run`.
pub type Responder = Arc<dyn Fn(&str) -> Option<Script> + Send + Sync>;

pub struct FakeCanvas {
    store: MemoryCanvasStore,
    config: Mutex<CanvasConfig>,
    script: Mutex<Script>,
    responder: Mutex<Option<Responder>>,
    service: Mutex<Option<Arc<dyn MailService>>>,
    events: (
        async_channel::Sender<CanvasEvent>,
        async_channel::Receiver<CanvasEvent>,
    ),
    undone: Mutex<Vec<ActionId>>,
}

impl Default for FakeCanvas {
    fn default() -> Self {
        FakeCanvas::new()
    }
}

impl FakeCanvas {
    pub fn new() -> FakeCanvas {
        FakeCanvas {
            store: MemoryCanvasStore::new(),
            config: Mutex::new(CanvasConfig::default()),
            script: Mutex::new(Script::Answer(vec![Block::Paragraph {
                text: vec![Span::plain("Nothing needs you right now.")],
            }])),
            responder: Mutex::new(None),
            service: Mutex::new(None),
            events: async_channel::unbounded(),
            undone: Mutex::new(Vec::new()),
        }
    }

    /// Answer every run with `script` from now on (a responder set
    /// before is dropped: the script asked for wins).
    pub fn set_script(&self, script: Script) {
        *self.script.lock() = script;
        *self.responder.lock() = None;
    }

    /// Choose the script of each ask from its prompt (the demo).
    pub fn set_responder(&self, responder: Option<Responder>) {
        *self.responder.lock() = responder;
    }

    /// Apply scripted actions, and their undo, through `service` (as the
    /// real engine applies undo through `MailService`).
    pub fn set_mail_service(&self, service: Arc<dyn MailService>) {
        *self.service.lock() = Some(service);
    }

    /// Actions undone so far (tests).
    pub fn undone(&self) -> Vec<ActionId> {
        self.undone.lock().clone()
    }

    /// Record an action as the agent would (tests, demo).
    pub fn record(&self, doc: &DocId, run: &RunId, record: ActionRecord) -> Result<ActionId> {
        let id = self
            .store
            .append_action(run, doc, Timestamp::now(), &record)?;
        self.emit(CanvasEvent::ActionRecorded {
            doc: doc.clone(),
            action: id,
        });
        Ok(id)
    }

    /// Play the agent of a running ask (one started on [`Script::Hang`]):
    /// put `text` as its answer under its status (replacing what it wrote
    /// before), and finish the run when `done`. Tests stream an answer in
    /// steps this way.
    pub fn stream(&self, run: &RunId, text: &str, done: bool) -> Result<()> {
        for summary in self.store.list_docs(usize::MAX)? {
            for mut info in self.store.runs(&summary.id)? {
                if &info.id != run || info.state != RunState::Running {
                    continue;
                }
                let mut d = self.load(&summary.id)?;
                let status = d
                    .blocks
                    .iter()
                    .find_map(|n| match &n.block {
                        Block::AgentStatus { run: r, .. } if r == run => Some(n.id.clone()),
                        _ => None,
                    })
                    .ok_or_else(|| Error::not_found("the run's status"))?;
                let paragraph = Block::Paragraph {
                    text: vec![Span::plain(text)],
                };
                let written = d.blocks.iter().find_map(|n| {
                    matches!(&n.origin, Origin::Agent { run: r } if r == run).then(|| n.id.clone())
                });
                let op = match written {
                    Some(id) => CanvasOp::Replace {
                        id,
                        block: Box::new(paragraph),
                    },
                    None => CanvasOp::Insert {
                        position: Position::After { id: status.clone() },
                        blocks: vec![(None, paragraph)],
                    },
                };
                self.apply(&mut d, &Author::Agent(run.clone()), &[op])?;
                if done {
                    self.set_status(&mut d, &status, run, AgentState::Done)?;
                    info.state = RunState::Done;
                    info.finished_at = Some(Timestamp::now());
                    self.store.put_run(&info)?;
                    self.emit(CanvasEvent::RunChanged {
                        run: run.clone(),
                        doc: summary.id.clone(),
                        state: RunState::Done,
                    });
                }
                return Ok(());
            }
        }
        Err(Error::not_found(format!("running canvas run {}", run.0)))
    }

    fn emit(&self, event: CanvasEvent) {
        let _ = self.events.0.try_send(event);
    }

    fn load(&self, id: &DocId) -> Result<CanvasDoc> {
        self.store
            .load(id)
            .and_then(|d| d.ok_or_else(|| Error::not_found(format!("canvas {id}"))))
    }

    fn apply(
        &self,
        doc: &mut CanvasDoc,
        author: &Author,
        ops: &[CanvasOp],
    ) -> Result<Vec<BlockId>> {
        let ids = apply_ops(doc, author, ops, Timestamp::now()).map_err(Error::invalid)?;
        self.store.save(doc)?;
        self.emit(CanvasEvent::DocChanged {
            doc: doc.id.clone(),
            version: doc.version,
        });
        Ok(ids)
    }

    fn set_status(
        &self,
        doc: &mut CanvasDoc,
        status: &BlockId,
        run: &RunId,
        state: AgentState,
    ) -> Result<()> {
        self.apply(
            doc,
            &Author::Engine,
            &[CanvasOp::Replace {
                id: status.clone(),
                block: Box::new(Block::AgentStatus {
                    run: run.clone(),
                    state,
                    detail: String::new(),
                }),
            }],
        )
        .map(|_| ())
    }
}

impl FakeCanvas {
    /// Take scripted actions for `run`: apply them, record them, and list
    /// them in one "actions taken" block after `after` (as the engine
    /// mirrors recorded actions).
    fn act(
        &self,
        doc: &mut CanvasDoc,
        run: &RunId,
        after: BlockId,
        actions: Vec<ScriptedAction>,
    ) -> Result<()> {
        let service = self.service.lock().clone();
        let mut entries = Vec::new();
        for action in actions {
            let mut record = action.record;
            if let Some(service) = &service {
                for change in &action.apply {
                    if let Err(error) = service.apply(change)
                        && let ActionRecord::Mail(mail) = &mut record
                    {
                        mail.ok = false;
                        mail.error = Some(error.to_string());
                    }
                }
            }
            let at = Timestamp::now();
            let id = self.store.append_action(run, &doc.id, at, &record)?;
            let (summary, threads, failed) = match &record {
                ActionRecord::Mail(mail) => (
                    mail.summary.clone(),
                    mail.threads
                        .iter()
                        .map(|(account, thread)| MailRef {
                            account: String::new(),
                            account_id: Some(*account),
                            thread: thread.clone(),
                            message: None,
                        })
                        .collect(),
                    !mail.ok,
                ),
                ActionRecord::Shell { command, .. } => {
                    (format!("Ran `{command}`"), Vec::new(), false)
                }
                ActionRecord::File { summary, .. } => (summary.clone(), Vec::new(), false),
            };
            entries.push(ActionEntry {
                id,
                at,
                summary,
                kind: record.tag(),
                threads,
                undoable: record.undoable(),
                undone: false,
                failed,
            });
            self.emit(CanvasEvent::ActionRecorded {
                doc: doc.id.clone(),
                action: id,
            });
        }
        self.apply(
            doc,
            &Author::Engine,
            &[CanvasOp::Insert {
                position: Position::After { id: after },
                blocks: vec![(
                    None,
                    Block::ActionLog {
                        run: run.clone(),
                        entries,
                    },
                )],
            }],
        )?;
        Ok(())
    }
}

impl Canvas for FakeCanvas {
    fn subscribe(&self) -> async_channel::Receiver<CanvasEvent> {
        self.events.1.clone()
    }
    fn list_docs(&self, limit: usize) -> Result<Vec<DocSummary>> {
        self.store.list_docs(limit)
    }
    fn doc(&self, id: &DocId) -> Result<Option<CanvasDoc>> {
        self.store.load(id)
    }
    fn briefing_doc(&self, day: LocalDay) -> Result<CanvasDoc> {
        let id = DocId::briefing(day);
        if let Some(doc) = self.store.load(&id)? {
            return Ok(doc);
        }
        let doc = CanvasDoc::new(
            id,
            DocKind::Briefing { day },
            day.to_string(),
            Timestamp::now(),
        );
        self.store.save(&doc)?;
        self.emit(CanvasEvent::DocsListChanged);
        Ok(doc)
    }
    fn new_page(&self, title: &str) -> Result<CanvasDoc> {
        let doc = CanvasDoc::new(DocId::new_page(), DocKind::Page, title, Timestamp::now());
        self.store.save(&doc)?;
        self.emit(CanvasEvent::DocsListChanged);
        Ok(doc)
    }
    fn delete_doc(&self, id: &DocId) -> Result<()> {
        self.store.delete(id)?;
        self.emit(CanvasEvent::DocsListChanged);
        Ok(())
    }
    fn apply_user_ops(&self, doc: &DocId, ops: Vec<CanvasOp>) -> Result<u64> {
        let mut d = self.load(doc)?;
        self.apply(&mut d, &Author::User, &ops)?;
        Ok(d.version)
    }
    fn start_run(&self, doc: &DocId, kind: RunKind) -> Result<RunId> {
        let mut d = self.load(doc)?;
        let run = RunId::mint();
        let position = match &kind {
            RunKind::Ask { anchor, .. } => Position::After { id: anchor.clone() },
            _ => Position::End,
        };
        let status = self.apply(
            &mut d,
            &Author::Engine,
            &[CanvasOp::Insert {
                position,
                blocks: vec![(
                    None,
                    Block::AgentStatus {
                        run: run.clone(),
                        state: AgentState::Thinking,
                        detail: String::new(),
                    },
                )],
            }],
        )?[0]
            .clone();
        // As the real engine: the ask names the run that answers it.
        if let RunKind::Ask { prompt, anchor } = &kind
            && matches!(d.block(anchor).map(|n| &n.block), Some(Block::Ask { .. }))
        {
            self.apply(
                &mut d,
                &Author::Engine,
                &[CanvasOp::Replace {
                    id: anchor.clone(),
                    block: Box::new(Block::Ask {
                        prompt: prompt.clone(),
                        run: Some(run.clone()),
                    }),
                }],
            )?;
        }
        let mut info = RunInfo {
            id: run.clone(),
            doc: doc.clone(),
            kind,
            state: RunState::Running,
            started_at: Timestamp::now(),
            finished_at: None,
            model: Some("scripted".into()),
            error: None,
        };
        let responder = self.responder.lock().clone();
        let script = match (&info.kind, responder) {
            (RunKind::Ask { prompt, .. }, Some(responder)) => responder(prompt),
            _ => None,
        }
        .unwrap_or_else(|| self.script.lock().clone());
        let (script, actions) = match script {
            Script::Act(blocks, actions) => (Script::Answer(blocks), actions),
            other => (other, Vec::new()),
        };
        match script {
            Script::Answer(blocks) => {
                let ids = self.apply(
                    &mut d,
                    &Author::Agent(run.clone()),
                    &[CanvasOp::Insert {
                        position: Position::After { id: status.clone() },
                        blocks: blocks.into_iter().map(|b| (None, b)).collect(),
                    }],
                )?;
                if !actions.is_empty() {
                    let after = ids.last().cloned().unwrap_or_else(|| status.clone());
                    self.act(&mut d, &run, after, actions)?;
                }
                self.set_status(&mut d, &status, &run, AgentState::Done)?;
                // As the real engine: an ask-in-place answer is not a new
                // briefing, so "Briefing written at" keeps its time.
                if !matches!(info.kind, RunKind::Ask { .. }) {
                    d.generated_at = Some(Timestamp::now());
                }
                self.store.save(&d)?;
                info.state = RunState::Done;
                info.finished_at = Some(Timestamp::now());
            }
            Script::Fail(message) => {
                self.set_status(
                    &mut d,
                    &status,
                    &run,
                    AgentState::Failed {
                        message: message.clone(),
                    },
                )?;
                info.state = RunState::Failed;
                info.error = Some(message);
                info.finished_at = Some(Timestamp::now());
            }
            Script::Hang => {}
            Script::Act(..) => unreachable!("taken apart above"),
        }
        self.store.put_run(&info)?;
        self.emit(CanvasEvent::RunChanged {
            run: run.clone(),
            doc: doc.clone(),
            state: info.state,
        });
        Ok(run)
    }
    fn cancel_run(&self, run: &RunId) -> Result<()> {
        let docs = self.store.list_docs(usize::MAX)?;
        for summary in docs {
            for mut info in self.store.runs(&summary.id)? {
                if &info.id == run && info.state == RunState::Running {
                    let mut d = self.load(&summary.id)?;
                    let status = d.blocks.iter().find_map(|n| match &n.block {
                        Block::AgentStatus { run: r, .. } if r == run => Some(n.id.clone()),
                        _ => None,
                    });
                    if let Some(status) = status {
                        self.set_status(&mut d, &status, run, AgentState::Cancelled)?;
                    }
                    info.state = RunState::Cancelled;
                    info.finished_at = Some(Timestamp::now());
                    self.store.put_run(&info)?;
                    self.emit(CanvasEvent::RunChanged {
                        run: run.clone(),
                        doc: summary.id.clone(),
                        state: RunState::Cancelled,
                    });
                    return Ok(());
                }
            }
        }
        Err(Error::not_found(format!("running canvas run {}", run.0)))
    }
    fn runs(&self, doc: &DocId) -> Result<Vec<RunInfo>> {
        self.store.runs(doc)
    }
    fn actions(&self, doc: &DocId) -> Result<Vec<StoredAction>> {
        self.store.actions(doc)
    }
    fn undo_action(&self, action: ActionId) -> Result<()> {
        let stored = self
            .store
            .action(action)?
            .ok_or_else(|| Error::not_found(format!("canvas action {}", action.0)))?;
        if stored.undone_at.is_some() {
            return Err(Error::invalid("this action was already undone"));
        }
        if !stored.record.undoable() {
            return Err(Error::invalid("this action cannot be undone"));
        }
        let service = self.service.lock().clone();
        if let (Some(service), ActionRecord::Mail(mail)) = (service, &stored.record) {
            for undo in &mail.undo {
                service.apply(undo)?;
            }
            if mail.undo.is_empty()
                && let Some((account, draft)) = &mail.draft
            {
                service.discard_draft(*account, &DraftId::new(draft.clone()))?;
            }
        }
        self.store.mark_undone(action, Timestamp::now())?;
        self.undone.lock().push(action);
        self.emit(CanvasEvent::ActionRecorded {
            doc: stored.doc,
            action,
        });
        Ok(())
    }
    fn tool_host(&self) -> Arc<dyn CanvasToolHost> {
        Arc::new(DemoToolHost)
    }
    fn principal_for_token(&self, _token: &str) -> Option<CanvasPrincipal> {
        None
    }
    fn mark_seen(&self, at: Timestamp) -> Result<()> {
        self.store.set_meta("last_seen_at", &at.0.to_string())
    }
    fn config(&self) -> CanvasConfig {
        self.config.lock().clone()
    }
    fn set_config(&self, config: CanvasConfig) -> Result<()> {
        *self.config.lock() = config;
        Ok(())
    }
    fn shutdown(&self) {}
}

/// The tool host of the scripted canvas: lists the canvas tools and
/// refuses calls (no agent is connected to the demo canvas).
pub struct DemoToolHost;

impl CanvasToolHost for DemoToolHost {
    fn tools(&self) -> Vec<rumomail_core::canvas::CanvasToolSpec> {
        crate::tools::specs()
    }
    fn call(
        &self,
        _principal: &CanvasPrincipal,
        tool: &str,
        _args: serde_json::Value,
    ) -> Result<serde_json::Value> {
        Err(Error::invalid(format!(
            "{tool}: the demo canvas has no agent connection"
        )))
    }
    fn record_mail_action(
        &self,
        _principal: &CanvasPrincipal,
        _action: rumomail_core::canvas::CanvasMailAction,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumomail_core::canvas::CanvasMailAction;

    #[test]
    fn fake_canvas_runs_asks_cancels_and_undoes() {
        let canvas = FakeCanvas::new();
        let events = canvas.subscribe();
        let day = LocalDay::parse("2026-12-19").unwrap();
        let doc = canvas.briefing_doc(day).unwrap();
        let version = canvas
            .apply_user_ops(
                &doc.id,
                vec![CanvasOp::Insert {
                    position: Position::End,
                    blocks: vec![(
                        Some(BlockId("ask-1".into())),
                        Block::Ask {
                            prompt: "What needs me?".into(),
                            run: None,
                        },
                    )],
                }],
            )
            .unwrap();
        assert_eq!(version, 1);
        let run = canvas
            .start_run(
                &doc.id,
                RunKind::Ask {
                    prompt: "What needs me?".into(),
                    anchor: BlockId("ask-1".into()),
                },
            )
            .unwrap();
        let d = canvas.doc(&doc.id).unwrap().unwrap();
        let kinds: Vec<&str> = d.blocks.iter().map(|n| n.block.kind()).collect();
        assert_eq!(
            kinds,
            ["ask", "agent_status", "paragraph"],
            "the answer lands after the ask"
        );
        assert!(matches!(
            &d.blocks[1].block,
            Block::AgentStatus {
                state: AgentState::Done,
                ..
            }
        ));
        assert_eq!(canvas.runs(&doc.id).unwrap()[0].state, RunState::Done);
        assert!(
            matches!(&d.blocks[0].block, Block::Ask { run: Some(r), .. } if *r == run),
            "the ask names the run that answered it"
        );
        assert_eq!(d.generated_at, None, "an answer is not a new briefing");
        assert!(events.try_recv().is_ok());

        canvas.set_script(Script::Hang);
        let hanging = canvas
            .start_run(&doc.id, RunKind::Refresh { since: None })
            .unwrap();
        canvas.cancel_run(&hanging).unwrap();
        assert!(canvas.cancel_run(&hanging).is_err(), "already finished");
        let _ = run;

        let action = canvas
            .record(
                &doc.id,
                &hanging,
                ActionRecord::Mail(CanvasMailAction {
                    tool: "archive".into(),
                    account: None,
                    summary: "Archived 2 newsletters".into(),
                    threads: vec![],
                    undo: vec![rumomail_core::mutation::MailAction::Unarchive { threads: vec![] }],
                    draft: None,
                    ok: true,
                    error: None,
                }),
            )
            .unwrap();
        canvas.undo_action(action).unwrap();
        assert_eq!(canvas.undone(), vec![action]);
        assert!(canvas.undo_action(action).is_err());
    }
}
