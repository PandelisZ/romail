//! The activity recorder: the one [`ActivitySink`] of the app.
//!
//! [`ActivitySink::note`] only pushes onto a channel (a few hundred
//! nanoseconds; the UI thread calls it). A worker thread collects notes for
//! up to [`BATCH_WINDOW`] or [`MAX_BATCH`] notes, looks each thread up in
//! the mail cache (sender, list, subject, labels, arrival) and appends the
//! batch in **one** write transaction.
//!
//! Privacy, enforced here: a message the one-time-code detector flags is
//! not recorded at all; subjects, values and queries are cut
//! (`rumomail_core::learn`); bodies are never read. With recording switched
//! off ([`ActivityRecorder::set_enabled`]) notes are dropped at the door.

use rumomail_core::ids::ThreadKey;
use rumomail_core::learn::{
    ActivityKind, ActivityNote, ActivityRecord, ActivitySink, LearningStore, QUERY_MAX_CHARS,
    SUBJECT_MAX_CHARS, VALUE_MAX_CHARS, cut_chars,
};
use rumomail_core::model::{Message, ThreadDetail, system_labels};
use rumomail_core::otp::{OneTimeCodeScanner, OtpInput};
use rumomail_core::store::MailStore;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How long the worker waits for more notes before writing a batch.
pub const BATCH_WINDOW: Duration = Duration::from_millis(250);
/// Most notes written in one transaction.
pub const MAX_BATCH: usize = 256;

enum Msg {
    Note(ActivityNote),
    Flush(mpsc::Sender<()>),
}

/// See the module docs. Cheap to share (`Arc`); dropping the last handle
/// ends the worker after it wrote what was queued.
pub struct ActivityRecorder {
    tx: mpsc::Sender<Msg>,
    enabled: AtomicBool,
}

/// What the worker needs.
#[derive(Clone)]
pub struct RecorderDeps {
    pub mail: Arc<dyn MailStore>,
    pub learn: Arc<dyn LearningStore>,
    pub scanner: Option<Arc<dyn OneTimeCodeScanner>>,
}

impl ActivityRecorder {
    /// Start the worker thread.
    pub fn spawn(deps: RecorderDeps, enabled: bool) -> Arc<ActivityRecorder> {
        let (tx, rx) = mpsc::channel::<Msg>();
        let spawned = std::thread::Builder::new()
            .name("rumomail-activity".into())
            .spawn(move || run(deps, rx));
        if let Err(error) = spawned {
            tracing::warn!(%error, "could not start the activity recorder");
        }
        Arc::new(ActivityRecorder {
            tx,
            enabled: AtomicBool::new(enabled),
        })
    }

    /// "Learn from what I do".
    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::Relaxed);
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Block until everything noted so far is written (the heartbeat, before
    /// it reads the log; tests). Bounded wait.
    pub fn flush(&self) {
        let (tx, rx) = mpsc::channel();
        if self.tx.send(Msg::Flush(tx)).is_ok() {
            let _ = rx.recv_timeout(Duration::from_secs(5));
        }
    }
}

impl ActivitySink for ActivityRecorder {
    fn note(&self, note: ActivityNote) {
        if self.is_enabled() {
            let _ = self.tx.send(Msg::Note(note));
        }
    }
}

fn run(deps: RecorderDeps, rx: mpsc::Receiver<Msg>) {
    loop {
        let Ok(first) = rx.recv() else {
            return;
        };
        let mut notes = Vec::new();
        let mut flushes = Vec::new();
        let mut closed = false;
        let mut take = |msg: Msg, notes: &mut Vec<ActivityNote>| match msg {
            Msg::Note(note) => notes.push(note),
            Msg::Flush(done) => flushes.push(done),
        };
        take(first, &mut notes);
        let deadline = Instant::now() + BATCH_WINDOW;
        // A flush ends the window at once.
        while notes.len() < MAX_BATCH {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            match rx.recv_timeout(left) {
                Ok(msg @ Msg::Flush(_)) => {
                    take(msg, &mut notes);
                    // Drain whatever is already queued, then write.
                    while let Ok(msg) = rx.try_recv() {
                        take(msg, &mut notes);
                    }
                    break;
                }
                Ok(msg) => take(msg, &mut notes),
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    closed = true;
                    break;
                }
            }
        }
        if !notes.is_empty() {
            let records = enrich(&deps, &notes);
            if let Err(error) = deps.learn.append_activity(&records) {
                tracing::warn!(%error, "could not write the activity log");
            }
        }
        for done in flushes {
            let _ = done.send(());
        }
        if closed {
            return;
        }
    }
}

/// Turn notes into rows: one per thread (a note without threads, a search,
/// gives one row). Threads are looked up once per batch.
pub fn enrich(deps: &RecorderDeps, notes: &[ActivityNote]) -> Vec<ActivityRecord> {
    let mut threads: HashMap<ThreadKey, Option<ThreadDetail>> = HashMap::new();
    let mut out = Vec::new();
    for note in notes {
        let value = note.value.as_deref().map(|v| {
            let max = if note.kind == ActivityKind::Searched {
                QUERY_MAX_CHARS
            } else {
                VALUE_MAX_CHARS
            };
            cut_chars(v, max)
        });
        if note.threads.is_empty() {
            let mut record = ActivityRecord::new(note.ts, note.kind, note.source);
            record.value = value;
            out.push(record);
            continue;
        }
        for key in &note.threads {
            let detail = threads
                .entry(key.clone())
                .or_insert_with(|| deps.mail.get_thread(key).ok().flatten());
            let mut record = ActivityRecord::new(note.ts, note.kind, note.source);
            record.account = Some(key.account_id);
            record.thread = Some(key.thread_id.clone());
            record.value = value.clone();
            if let Some(detail) = detail.as_ref() {
                let Some(message) = pick_message(detail, note) else {
                    out.push(record);
                    continue;
                };
                if contains_code(deps.scanner.as_deref(), message) {
                    // Never record mail that carries a one-time code.
                    continue;
                }
                fill_from(&mut record, detail, message);
            }
            if note.message.is_some() && record.message.is_none() {
                record.message = note.message.clone();
            }
            out.push(record);
        }
    }
    out
}

/// The message a row describes: the note's own, else the newest one the
/// user did not write.
fn pick_message<'a>(detail: &'a ThreadDetail, note: &ActivityNote) -> Option<&'a Message> {
    let messages = || detail.messages.iter().map(|m| &m.message);
    if let Some(id) = &note.message
        && let Some(m) = messages().find(|m| &m.id == id)
    {
        return Some(m);
    }
    messages()
        .filter(|m| !m.has_label(system_labels::SENT) && !m.has_label(system_labels::DRAFT))
        .max_by_key(|m| m.date)
        .or_else(|| messages().max_by_key(|m| m.date))
}

pub(crate) fn contains_code(scanner: Option<&dyn OneTimeCodeScanner>, m: &Message) -> bool {
    let Some(scanner) = scanner else {
        return false;
    };
    scanner
        .detect(&OtpInput {
            from_name: m.from.name.as_deref(),
            from_email: &m.from.email,
            subject: &m.subject,
            plain: None,
            html_text: None,
            snippet: &m.snippet,
        })
        .is_some()
}

fn fill_from(record: &mut ActivityRecord, detail: &ThreadDetail, m: &Message) {
    let sender = m.from.email.trim().to_ascii_lowercase();
    if !sender.is_empty() {
        record.domain = sender.rsplit_once('@').map(|(_, d)| d.to_owned());
        record.sender = Some(sender);
    }
    if let Some(info) = &m.unsubscribe {
        record.newsletter = true;
        record.list = info
            .url
            .as_deref()
            .and_then(rumomail_core::unsubscribe::url_host)
            .map(str::to_ascii_lowercase)
            .or_else(|| info.mailto.as_ref().map(|t| t.to.to_ascii_lowercase()));
    }
    record.message = Some(m.id.clone());
    record.subject = cut_chars(&detail.summary.subject, SUBJECT_MAX_CHARS);
    record.labels = detail.summary.label_ids.clone();
    record.msg_date = Some(m.date);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memstore::MemoryLearningStore;
    use crate::testutil::{Mail, NoCodes};
    use rumomail_core::learn::{ActivityFilter, ActivitySource};
    use rumomail_core::mutation::MailAction;

    #[test]
    fn notes_are_enriched_batched_and_flushed_off_thread() {
        let mail = Mail::new();
        let a = mail.account();
        mail.add(
            a,
            "m1",
            "t1",
            "News <News@Letter.io>",
            "Weekly digest",
            10,
            true,
        );
        mail.add(a, "m2", "t2", "boss@work.com", "Budget", 20, false);
        let learn = Arc::new(MemoryLearningStore::new());
        let recorder = ActivityRecorder::spawn(
            RecorderDeps {
                mail: mail.store(),
                learn: learn.clone(),
                scanner: Some(Arc::new(NoCodes)),
            },
            true,
        );
        let threads = vec![ThreadKey::new(a, "t1"), ThreadKey::new(a, "t2")];
        for note in rumomail_core::learn::notes_for_action(
            &MailAction::Archive { threads },
            ActivitySource::Keyboard,
        ) {
            recorder.note(note);
        }
        recorder.note(
            ActivityNote::new(ActivityKind::Searched, ActivitySource::Keyboard, vec![])
                .value("x".repeat(500)),
        );
        recorder.flush();
        let rows = learn
            .list_activity(&ActivityFilter {
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rows.len(), 3);
        let news = rows
            .iter()
            .find(|r| r.thread.as_ref().is_some_and(|t| t.as_str() == "t1"))
            .unwrap();
        assert_eq!(news.source, ActivitySource::Keyboard);
        assert_eq!(news.kind, ActivityKind::Archived);
        assert_eq!(news.sender.as_deref(), Some("news@letter.io"));
        assert_eq!(news.domain.as_deref(), Some("letter.io"));
        assert!(news.newsletter);
        assert_eq!(news.list.as_deref(), Some("letter.io"));
        assert_eq!(news.subject, "Weekly digest");
        assert!(news.was_unread());
        let search = rows
            .iter()
            .find(|r| r.kind == ActivityKind::Searched)
            .unwrap();
        assert_eq!(
            search.value.as_ref().unwrap().chars().count(),
            QUERY_MAX_CHARS
        );
    }

    #[test]
    fn code_mail_is_never_recorded_and_disabled_recording_drops_notes() {
        let mail = Mail::new();
        let a = mail.account();
        mail.add(
            a,
            "m1",
            "t1",
            "no-reply@bank.com",
            "Your code is 482913",
            10,
            false,
        );
        let learn = Arc::new(MemoryLearningStore::new());
        let recorder = ActivityRecorder::spawn(
            RecorderDeps {
                mail: mail.store(),
                learn: learn.clone(),
                scanner: Some(Arc::new(crate::testutil::CodesInSubject)),
            },
            true,
        );
        recorder.note(ActivityNote::new(
            ActivityKind::Seen,
            ActivitySource::Mouse,
            vec![ThreadKey::new(a, "t1")],
        ));
        recorder.flush();
        let count = |learn: &MemoryLearningStore| {
            learn
                .list_activity(&ActivityFilter {
                    limit: 10,
                    ..Default::default()
                })
                .unwrap()
                .len()
        };
        assert_eq!(count(&learn), 0, "a code message leaves no trace");
        mail.add(a, "m2", "t2", "pal@x.com", "Lunch?", 20, false);
        recorder.set_enabled(false);
        recorder.note(ActivityNote::new(
            ActivityKind::Seen,
            ActivitySource::Mouse,
            vec![ThreadKey::new(a, "t2")],
        ));
        recorder.flush();
        assert_eq!(count(&learn), 0, "learning off: nothing written");
        recorder.set_enabled(true);
        recorder.note(
            ActivityNote::new(
                ActivityKind::Seen,
                ActivitySource::Mouse,
                vec![ThreadKey::new(a, "t2")],
            )
            .value("12000"),
        );
        recorder.flush();
        assert_eq!(count(&learn), 1);
    }
}
