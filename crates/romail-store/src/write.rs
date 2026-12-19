//! The write path: message upserts, label deltas, and the derived data
//! (thread aggregates, label membership, counts, FTS rows, contacts) that is
//! recomputed for every touched thread inside the same transaction.

use std::collections::{BTreeMap, BTreeSet};

use romail_core::backend::RemoteMessage;
use romail_core::ids::{AccountId, HistoryId, LabelId, MessageId, ThreadId};
use romail_core::model::{Address, Attachment, MessageBody, system_labels};
use romail_core::mutation::{LabelDelta, Mutation};
use romail_core::store::{ChangeSet, RemoteBatch};
use rusqlite::{Connection, OptionalExtension, params};

use crate::codec::{flags, from_json, label_flags, to_json};
use crate::db::R;
use crate::text;

/// Collects what one write transaction touched and turns it into derived
/// data plus a [`ChangeSet`] at the end ([`Tracker::finish`]).
pub(crate) struct Tracker {
    account: AccountId,
    touched: BTreeSet<String>,
    added: Vec<MessageId>,
    /// Net `(total, unread)` change per label, flushed once.
    counts: BTreeMap<LabelId, (i64, i64)>,
    labels_changed: BTreeSet<LabelId>,
    /// The account's own address (lower-case); loaded on first use so it is
    /// not recorded as a contact.
    own_email: Option<String>,
}

impl Tracker {
    pub(crate) fn new(account: AccountId) -> Self {
        Tracker {
            account,
            touched: BTreeSet::new(),
            added: Vec::new(),
            counts: BTreeMap::new(),
            labels_changed: BTreeSet::new(),
            own_email: None,
        }
    }

    pub(crate) fn touch(&mut self, thread: &str) {
        if !self.touched.contains(thread) {
            self.touched.insert(thread.to_owned());
        }
    }

    pub(crate) fn is_touched(&self, thread: &str) -> bool {
        self.touched.contains(thread)
    }

    fn own_email(&mut self, conn: &Connection) -> R<&str> {
        if self.own_email.is_none() {
            let email: Option<String> = conn
                .prepare_cached("SELECT email FROM accounts WHERE id = ?1")?
                .query_row([self.account.0], |r| r.get(0))
                .optional()?;
            self.own_email = Some(email.unwrap_or_default());
        }
        Ok(self.own_email.as_deref().unwrap_or_default())
    }

    /// Recompute every touched thread, flush label counts and report.
    pub(crate) fn finish(mut self, conn: &Connection) -> R<ChangeSet> {
        let mut changes = ChangeSet::empty(self.account);
        let touched = std::mem::take(&mut self.touched);
        for thread in touched {
            let thread = ThreadId(thread);
            match recompute_thread(conn, &mut self, &thread)? {
                Recomputed::Present => changes.threads_changed.push(thread),
                Recomputed::Removed => changes.threads_removed.push(thread),
                Recomputed::Absent => {}
            }
        }
        if !self.counts.is_empty() {
            let mut upsert = conn.prepare_cached(
                "INSERT INTO label_counts (account_id, label_id, total, unread)
                 VALUES (?1, ?2, MAX(?3, 0), MAX(?4, 0))
                 ON CONFLICT (account_id, label_id) DO UPDATE SET
                     total = MAX(total + ?3, 0), unread = MAX(unread + ?4, 0)",
            )?;
            let mut prune = conn.prepare_cached(
                "DELETE FROM label_counts
                 WHERE account_id = ?1 AND label_id = ?2 AND total = 0 AND unread = 0",
            )?;
            for (label, (total, unread)) in &self.counts {
                if *total == 0 && *unread == 0 {
                    continue;
                }
                upsert.execute(params![self.account.0, label.as_str(), total, unread])?;
                if *total < 0 {
                    prune.execute(params![self.account.0, label.as_str()])?;
                }
            }
        }
        changes.labels_changed = self.labels_changed.into_iter().collect();
        changes.messages_added = self.added;
        Ok(changes)
    }
}

// ---------------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------------

/// The stored columns of a message that come from the server, in comparable
/// form: an upsert that changes none of them writes nothing.
#[derive(PartialEq, Eq)]
struct MessageCols {
    thread_id: String,
    from_name: Option<String>,
    from_email: String,
    to_json: String,
    cc_json: String,
    bcc_json: String,
    reply_to_json: String,
    subject: String,
    snippet: String,
    date: i64,
    label_ids: String,
    size_estimate: i64,
    rfc822_message_id: Option<String>,
    in_reply_to: Option<String>,
    references_json: String,
    history_id: Option<i64>,
}

impl MessageCols {
    fn from_remote(rm: &RemoteMessage) -> Self {
        let m = &rm.message;
        MessageCols {
            thread_id: m.thread_id.0.clone(),
            from_name: m.from.name.clone().filter(|n| !n.trim().is_empty()),
            from_email: m.from.email.clone(),
            to_json: to_json(&m.to),
            cc_json: to_json(&m.cc),
            bcc_json: to_json(&m.bcc),
            reply_to_json: to_json(&m.reply_to),
            subject: m.subject.clone(),
            snippet: m.snippet.clone(),
            date: m.date.0,
            label_ids: to_json(&m.label_ids),
            size_estimate: m.size_estimate.min(i64::MAX as u64) as i64,
            rfc822_message_id: m.rfc822_message_id.clone(),
            in_reply_to: m.in_reply_to.clone(),
            references_json: to_json(&m.references),
            history_id: m.history_id.map(|h| h.0 as i64),
        }
    }

    /// Whether a change from `old` requires rewriting the FTS row.
    fn search_text_differs(&self, old: &MessageCols, has_body: bool) -> bool {
        self.subject != old.subject
            || self.from_name != old.from_name
            || self.from_email != old.from_email
            || self.to_json != old.to_json
            || self.cc_json != old.cc_json
            || self.bcc_json != old.bcc_json
            || (!has_body && self.snippet != old.snippet)
    }
}

struct StoredMessage {
    rowid: i64,
    cols: MessageCols,
    flags: i64,
    has_body: bool,
}

fn load_stored(conn: &Connection, account: AccountId, id: &str) -> R<Option<StoredMessage>> {
    let mut stmt = conn.prepare_cached(
        "SELECT rowid, thread_id, from_name, from_email, to_json, cc_json, bcc_json,
                reply_to_json, subject, snippet, date, label_ids, size_estimate,
                rfc822_message_id, in_reply_to, references_json, history_id, flags, has_body
         FROM messages WHERE account_id = ?1 AND id = ?2",
    )?;
    Ok(stmt
        .query_row(params![account.0, id], |r| {
            Ok(StoredMessage {
                rowid: r.get(0)?,
                cols: MessageCols {
                    thread_id: r.get(1)?,
                    from_name: r.get(2)?,
                    from_email: r.get(3)?,
                    to_json: r.get(4)?,
                    cc_json: r.get(5)?,
                    bcc_json: r.get(6)?,
                    reply_to_json: r.get(7)?,
                    subject: r.get(8)?,
                    snippet: r.get(9)?,
                    date: r.get(10)?,
                    label_ids: r.get(11)?,
                    size_estimate: r.get(12)?,
                    rfc822_message_id: r.get(13)?,
                    in_reply_to: r.get(14)?,
                    references_json: r.get(15)?,
                    history_id: r.get(16)?,
                },
                flags: r.get(17)?,
                has_body: r.get(18)?,
            })
        })
        .optional()?)
}

fn has_real_attachment(attachments: &[Attachment]) -> bool {
    attachments.iter().any(|a| !a.inline)
}

/// Insert or update one message from the server.
pub(crate) fn upsert_message(conn: &Connection, t: &mut Tracker, rm: &RemoteMessage) -> R<()> {
    let account = t.account;
    let m = &rm.message;
    let cols = MessageCols::from_remote(rm);
    let label_bits = label_flags(&m.label_ids);

    let Some(old) = load_stored(conn, account, m.id.as_str())? else {
        let attachment_bit = if rm.attachments_known && has_real_attachment(&m.attachments) {
            flags::ATTACHMENT
        } else {
            0
        };
        conn.prepare_cached(
            "INSERT INTO messages (account_id, id, thread_id, from_name, from_email, to_json,
                 cc_json, bcc_json, reply_to_json, subject, snippet, date, label_ids,
                 size_estimate, rfc822_message_id, in_reply_to, references_json, history_id,
                 flags, thread_date)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                     ?17, ?18, ?19, ?12)",
        )?
        .execute(params![
            account.0,
            m.id.as_str(),
            cols.thread_id,
            cols.from_name,
            cols.from_email,
            cols.to_json,
            cols.cc_json,
            cols.bcc_json,
            cols.reply_to_json,
            cols.subject,
            cols.snippet,
            cols.date,
            cols.label_ids,
            cols.size_estimate,
            cols.rfc822_message_id,
            cols.in_reply_to,
            cols.references_json,
            cols.history_id,
            label_bits | attachment_bit,
        ])?;
        let rowid = conn.last_insert_rowid();
        if rm.attachments_known && !m.attachments.is_empty() {
            write_attachments(conn, rowid, &m.attachments)?;
        }
        if let Some(body) = &rm.body {
            write_body_row(conn, rowid, body)?;
        }
        let filenames = if rm.attachments_known {
            join_filenames(&m.attachments)
        } else {
            String::new()
        };
        write_fts(
            conn,
            rowid,
            &FtsDoc {
                subject: &m.subject,
                sender: text::address_text(std::slice::from_ref(&m.from)),
                recipients: text::address_text(&m.to),
                cc: text::address_text(m.cc.iter().chain(m.bcc.iter())),
                body: text::body_index_text(&m.snippet, rm.body.as_ref()),
                filenames,
            },
        )?;
        record_contacts(conn, t, rm)?;
        t.added.push(m.id.clone());
        t.touch(&cols.thread_id);
        return Ok(());
    };

    let mut changed = false;
    let mut reindex = false;

    let mut new_flags = label_bits | (old.flags & flags::ATTACHMENT);
    if rm.attachments_known {
        let stored = crate::codec::load_attachments(conn, old.rowid)?;
        if stored != m.attachments {
            conn.prepare_cached("DELETE FROM attachments WHERE message_rowid = ?1")?
                .execute([old.rowid])?;
            write_attachments(conn, old.rowid, &m.attachments)?;
            changed = true;
            reindex = true;
        }
        new_flags = label_bits
            | if has_real_attachment(&m.attachments) {
                flags::ATTACHMENT
            } else {
                0
            };
    }

    if cols != old.cols || new_flags != old.flags {
        reindex |= cols.search_text_differs(&old.cols, old.has_body);
        conn.prepare_cached(
            "UPDATE messages SET thread_id = ?2, from_name = ?3, from_email = ?4, to_json = ?5,
                 cc_json = ?6, bcc_json = ?7, reply_to_json = ?8, subject = ?9, snippet = ?10,
                 date = ?11, label_ids = ?12, size_estimate = ?13, rfc822_message_id = ?14,
                 in_reply_to = ?15, references_json = ?16, history_id = ?17, flags = ?18
             WHERE rowid = ?1",
        )?
        .execute(params![
            old.rowid,
            cols.thread_id,
            cols.from_name,
            cols.from_email,
            cols.to_json,
            cols.cc_json,
            cols.bcc_json,
            cols.reply_to_json,
            cols.subject,
            cols.snippet,
            cols.date,
            cols.label_ids,
            cols.size_estimate,
            cols.rfc822_message_id,
            cols.in_reply_to,
            cols.references_json,
            cols.history_id,
            new_flags,
        ])?;
        changed = true;
    }

    if let Some(body) = &rm.body {
        let stored = if old.has_body {
            load_body(conn, old.rowid)?
        } else {
            None
        };
        if stored.as_ref() != Some(body) {
            write_body_row(conn, old.rowid, body)?;
            changed = true;
            reindex = true;
        }
    }

    if reindex {
        reindex_message(conn, old.rowid)?;
    }
    if changed {
        if old.cols.thread_id != cols.thread_id {
            t.touch(&old.cols.thread_id);
        }
        t.touch(&cols.thread_id);
    }
    Ok(())
}

fn write_attachments(conn: &Connection, rowid: i64, attachments: &[Attachment]) -> R<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO attachments (message_rowid, position, part_id, attachment_id, filename,
             mime_type, size, content_id, inline)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
    )?;
    for (position, a) in attachments.iter().enumerate() {
        stmt.execute(params![
            rowid,
            position as i64,
            a.part_id,
            a.id.as_str(),
            a.filename,
            a.mime_type,
            a.size.min(i64::MAX as u64) as i64,
            a.content_id,
            a.inline,
        ])?;
    }
    Ok(())
}

fn join_filenames(attachments: &[Attachment]) -> String {
    let mut out = String::new();
    for a in attachments {
        if !a.filename.is_empty() {
            out.push_str(&a.filename);
            out.push('\n');
        }
    }
    out
}

pub(crate) fn load_body(conn: &Connection, rowid: i64) -> R<Option<MessageBody>> {
    Ok(conn
        .prepare_cached("SELECT plain, html FROM bodies WHERE message_rowid = ?1")?
        .query_row([rowid], |r| {
            Ok(MessageBody {
                plain: r.get(0)?,
                html: r.get(1)?,
            })
        })
        .optional()?)
}

fn write_body_row(conn: &Connection, rowid: i64, body: &MessageBody) -> R<()> {
    conn.prepare_cached(
        "INSERT INTO bodies (message_rowid, plain, html) VALUES (?1, ?2, ?3)
         ON CONFLICT (message_rowid) DO UPDATE SET plain = excluded.plain, html = excluded.html",
    )?
    .execute(params![rowid, body.plain, body.html])?;
    let size = body.plain.as_deref().map_or(0, str::len) + body.html.as_deref().map_or(0, str::len);
    conn.prepare_cached("UPDATE messages SET has_body = 1, body_size = ?2 WHERE rowid = ?1")?
        .execute(params![rowid, size as i64])?;
    Ok(())
}

/// Store a fetched body and index it. `false` if the message is unknown.
pub(crate) fn put_body(
    conn: &Connection,
    account: AccountId,
    id: &MessageId,
    body: &MessageBody,
) -> R<bool> {
    let rowid: Option<i64> = conn
        .prepare_cached("SELECT rowid FROM messages WHERE account_id = ?1 AND id = ?2")?
        .query_row(params![account.0, id.as_str()], |r| r.get(0))
        .optional()?;
    let Some(rowid) = rowid else {
        return Ok(false);
    };
    write_body_row(conn, rowid, body)?;
    reindex_message(conn, rowid)?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// Full-text index
// ---------------------------------------------------------------------------

struct FtsDoc<'a> {
    subject: &'a str,
    sender: String,
    recipients: String,
    cc: String,
    body: String,
    filenames: String,
}

fn write_fts(conn: &Connection, rowid: i64, doc: &FtsDoc<'_>) -> R<()> {
    conn.prepare_cached(
        "INSERT OR REPLACE INTO messages_fts
             (rowid, subject, sender, recipients, cc, body, filenames)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?
    .execute(params![
        rowid,
        doc.subject,
        doc.sender,
        doc.recipients,
        doc.cc,
        doc.body,
        doc.filenames
    ])?;
    Ok(())
}

/// Rebuild a message's FTS row from what is stored (the index is
/// contentless, so a replacement must supply every column again).
pub(crate) fn reindex_message(conn: &Connection, rowid: i64) -> R<()> {
    let row = conn
        .prepare_cached(
            "SELECT subject, from_name, from_email, to_json, cc_json, bcc_json, snippet
             FROM messages WHERE rowid = ?1",
        )?
        .query_row([rowid], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
            ))
        })
        .optional()?;
    let Some((subject, from_name, from_email, to, cc, bcc, snippet)) = row else {
        return Ok(());
    };
    let from = Address {
        name: from_name,
        email: from_email,
    };
    let to: Vec<Address> = from_json(&to);
    let cc: Vec<Address> = from_json(&cc);
    let bcc: Vec<Address> = from_json(&bcc);
    let body = load_body(conn, rowid)?;
    let filenames = join_filenames(&crate::codec::load_attachments(conn, rowid)?);
    write_fts(
        conn,
        rowid,
        &FtsDoc {
            subject: &subject,
            sender: text::address_text(std::slice::from_ref(&from)),
            recipients: text::address_text(&to),
            cc: text::address_text(cc.iter().chain(bcc.iter())),
            body: text::body_index_text(&snippet, body.as_ref()),
            filenames,
        },
    )
}

// ---------------------------------------------------------------------------
// Deletes
// ---------------------------------------------------------------------------

fn delete_message_row(conn: &Connection, rowid: i64) -> R<()> {
    conn.prepare_cached("DELETE FROM messages_fts WHERE rowid = ?1")?
        .execute([rowid])?;
    // Bodies and attachment rows go with it (ON DELETE CASCADE).
    conn.prepare_cached("DELETE FROM messages WHERE rowid = ?1")?
        .execute([rowid])?;
    Ok(())
}

fn delete_message(conn: &Connection, t: &mut Tracker, id: &str) -> R<()> {
    let found: Option<(i64, String)> = conn
        .prepare_cached("SELECT rowid, thread_id FROM messages WHERE account_id = ?1 AND id = ?2")?
        .query_row(params![t.account.0, id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    if let Some((rowid, thread)) = found {
        delete_message_row(conn, rowid)?;
        t.touch(&thread);
    }
    Ok(())
}

/// `(rowid, id)` of every message of a thread.
fn thread_message_ids(
    conn: &Connection,
    account: AccountId,
    thread: &str,
) -> R<Vec<(i64, String)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT rowid, id FROM messages WHERE account_id = ?1 AND thread_id = ?2",
    )?;
    let rows = stmt.query_map(params![account.0, thread], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

// ---------------------------------------------------------------------------
// Label deltas
// ---------------------------------------------------------------------------

fn apply_delta_row(
    conn: &Connection,
    rowid: i64,
    labels_json: &str,
    old_flags: i64,
    delta: &LabelDelta,
) -> R<bool> {
    let mut labels: Vec<LabelId> = from_json(labels_json);
    if !delta.apply_to(&mut labels) {
        return Ok(false);
    }
    let new_flags = label_flags(&labels) | (old_flags & flags::ATTACHMENT);
    conn.prepare_cached("UPDATE messages SET label_ids = ?2, flags = ?3 WHERE rowid = ?1")?
        .execute(params![rowid, to_json(&labels), new_flags])?;
    Ok(true)
}

/// Apply `delta` to every message of `thread`. Touches the thread if any
/// message changed.
pub(crate) fn apply_delta_to_thread(
    conn: &Connection,
    t: &mut Tracker,
    thread: &str,
    delta: &LabelDelta,
) -> R<()> {
    let rows: Vec<(i64, String, i64)> = {
        let mut stmt = conn.prepare_cached(
            "SELECT rowid, label_ids, flags FROM messages WHERE account_id = ?1 AND thread_id = ?2",
        )?;
        let rows = stmt.query_map(params![t.account.0, thread], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut changed = false;
    for (rowid, labels, old_flags) in rows {
        changed |= apply_delta_row(conn, rowid, &labels, old_flags, delta)?;
    }
    if changed {
        t.touch(thread);
    }
    Ok(())
}

/// Apply `delta` to one message; unknown ids are ignored. With
/// `only_if_touched`, messages of threads this transaction has not touched
/// are left alone (used when re-overlaying pending mutations).
pub(crate) fn apply_delta_to_message(
    conn: &Connection,
    t: &mut Tracker,
    id: &str,
    delta: &LabelDelta,
    only_if_touched: bool,
) -> R<()> {
    let found: Option<(i64, String, String, i64)> = conn
        .prepare_cached(
            "SELECT rowid, thread_id, label_ids, flags FROM messages
             WHERE account_id = ?1 AND id = ?2",
        )?
        .query_row(params![t.account.0, id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .optional()?;
    let Some((rowid, thread, labels, old_flags)) = found else {
        return Ok(());
    };
    if only_if_touched && !t.is_touched(&thread) {
        return Ok(());
    }
    if apply_delta_row(conn, rowid, &labels, old_flags, delta)? {
        t.touch(&thread);
    }
    Ok(())
}

/// The local effect of a mutation (nothing for draft mutations).
pub(crate) fn apply_mutation_effect(
    conn: &Connection,
    t: &mut Tracker,
    mutation: &Mutation,
) -> R<()> {
    let Some(delta) = mutation.label_delta() else {
        return Ok(());
    };
    for thread in mutation.thread_ids() {
        apply_delta_to_thread(conn, t, thread.as_str(), &delta)?;
    }
    for message in mutation.message_ids() {
        apply_delta_to_message(conn, t, message.as_str(), &delta, false)?;
    }
    Ok(())
}

/// Re-apply the label deltas of pending outbox entries to the threads this
/// transaction touched, in outbox order, so optimistic state survives stale
/// server data.
fn overlay_pending(conn: &Connection, t: &mut Tracker) -> R<()> {
    if t.touched.is_empty() {
        return Ok(());
    }
    let pending: Vec<String> = {
        let mut stmt = conn.prepare_cached(
            "SELECT mutation FROM outbox WHERE account_id = ?1 AND state = 0 ORDER BY id",
        )?;
        let rows = stmt.query_map([t.account.0], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for json in pending {
        let Ok(mutation) = serde_json::from_str::<Mutation>(&json) else {
            continue;
        };
        let Some(delta) = mutation.label_delta() else {
            continue;
        };
        for thread in mutation.thread_ids() {
            if t.is_touched(thread.as_str()) {
                apply_delta_to_thread(conn, t, thread.as_str(), &delta)?;
            }
        }
        for message in mutation.message_ids() {
            apply_delta_to_message(conn, t, message.as_str(), &delta, true)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Remote batches
// ---------------------------------------------------------------------------

pub(crate) fn apply_remote_batch(
    conn: &Connection,
    account: AccountId,
    batch: &RemoteBatch,
) -> R<ChangeSet> {
    let mut t = Tracker::new(account);

    // STUB (store owner): `RemoteBatch::label_sets` (IMAP reports complete
    // label sets, not deltas) is not applied yet. Refuse rather than drop
    // the change silently.
    if !batch.label_sets.is_empty() {
        return Err(
            romail_core::Error::unimplemented("MailStore::apply_remote_batch(label_sets)").into(),
        );
    }

    for thread in &batch.threads {
        // The cached message set is replaced: drop what the server no longer
        // has, except local messages that are not sent yet.
        let existing = thread_message_ids(conn, account, thread.id.as_str())?;
        for (rowid, id) in existing {
            let keep = id.starts_with(romail_core::ids::LOCAL_ID_PREFIX)
                || thread.messages.iter().any(|m| m.message.id.as_str() == id);
            if !keep {
                delete_message_row(conn, rowid)?;
                t.touch(thread.id.as_str());
            }
        }
        for message in &thread.messages {
            upsert_message(conn, &mut t, message)?;
        }
    }
    for message in &batch.messages {
        upsert_message(conn, &mut t, message)?;
    }
    for (id, delta) in &batch.label_changes {
        apply_delta_to_message(conn, &mut t, id.as_str(), delta, false)?;
    }
    for id in &batch.deleted_messages {
        delete_message(conn, &mut t, id.as_str())?;
    }
    for thread in &batch.deleted_threads {
        for (rowid, _) in thread_message_ids(conn, account, thread.as_str())? {
            delete_message_row(conn, rowid)?;
        }
        t.touch(thread.as_str());
    }

    overlay_pending(conn, &mut t)?;

    if let Some(history_id) = batch.history_id {
        advance_history_id(conn, account, history_id)?;
    }
    if let Some(cursor) = &batch.cursor {
        crate::accounts::set_sync_cursor(conn, account, cursor)?;
    }
    if let Some(backfill) = &batch.backfill {
        crate::accounts::set_backfill_state(conn, account, backfill)?;
    }
    t.finish(conn)
}

fn advance_history_id(conn: &Connection, account: AccountId, history_id: HistoryId) -> R<()> {
    conn.prepare_cached(
        "INSERT INTO sync_state (account_id, history_id) VALUES (?1, ?2)
         ON CONFLICT (account_id) DO UPDATE SET
             history_id = MAX(COALESCE(history_id, 0), excluded.history_id)",
    )?
    .execute(params![account.0, history_id.0 as i64])?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Thread aggregates, membership, counts
// ---------------------------------------------------------------------------

enum Recomputed {
    /// The thread exists after the recompute.
    Present,
    /// It existed and has no messages left.
    Removed,
    /// It was not in the cache and still is not.
    Absent,
}

struct OldThread {
    last_date: i64,
    unread: bool,
    membership: Vec<LabelId>,
    /// Everything else, serialised, to detect "nothing changed".
    fingerprint: String,
}

struct AggregateRow {
    from_name: Option<String>,
    from_email: String,
    subject: String,
    snippet: String,
    date: i64,
    labels: Vec<LabelId>,
    flags: i64,
}

fn recompute_thread(conn: &Connection, t: &mut Tracker, thread: &ThreadId) -> R<Recomputed> {
    let account = t.account;
    let old: Option<OldThread> = conn
        .prepare_cached(
            "SELECT last_date, unread, membership,
                    subject || char(31) || snippet || char(31) || participants || char(31) ||
                    message_count || char(31) || starred || important || has_attachments ||
                    has_draft || char(31) || label_ids
             FROM threads WHERE account_id = ?1 AND id = ?2",
        )?
        .query_row(params![account.0, thread.as_str()], |r| {
            Ok(OldThread {
                last_date: r.get(0)?,
                unread: r.get(1)?,
                membership: from_json(&r.get::<_, String>(2)?),
                fingerprint: r.get(3)?,
            })
        })
        .optional()?;

    let rows: Vec<AggregateRow> = {
        let mut stmt = conn.prepare_cached(
            "SELECT from_name, from_email, subject, snippet, date, label_ids, flags
             FROM messages WHERE account_id = ?1 AND thread_id = ?2 ORDER BY date, rowid",
        )?;
        let rows = stmt.query_map(params![account.0, thread.as_str()], |r| {
            Ok(AggregateRow {
                from_name: r.get(0)?,
                from_email: r.get(1)?,
                subject: r.get(2)?,
                snippet: r.get(3)?,
                date: r.get(4)?,
                labels: from_json(&r.get::<_, String>(5)?),
                flags: r.get(6)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    if rows.is_empty() {
        let Some(old) = old else {
            return Ok(Recomputed::Absent);
        };
        remove_membership(conn, t, thread, &old.membership, old.last_date, old.unread)?;
        conn.prepare_cached("DELETE FROM threads WHERE account_id = ?1 AND id = ?2")?
            .execute(params![account.0, thread.as_str()])?;
        return Ok(Recomputed::Removed);
    }

    // Membership: trashed/spam messages contribute only TRASH/SPAM.
    let hidden = flags::TRASH | flags::SPAM;
    let mut membership: BTreeSet<LabelId> = BTreeSet::new();
    for row in &rows {
        if row.flags & flags::TRASH != 0 {
            membership.insert(LabelId::new(system_labels::TRASH));
        } else if row.flags & flags::SPAM != 0 {
            membership.insert(LabelId::new(system_labels::SPAM));
        } else {
            membership.extend(row.labels.iter().cloned());
            membership.insert(LabelId::new(system_labels::ALL_MAIL));
        }
    }
    let membership: Vec<LabelId> = membership.into_iter().collect();

    // Summary: over the visible messages if there are any, else over all.
    let any_visible = rows.iter().any(|r| r.flags & hidden == 0);
    let visible = || {
        rows.iter()
            .filter(move |r| !any_visible || r.flags & hidden == 0)
    };
    let first = visible().next().expect("thread has at least one message");
    let newest = visible()
        .max_by_key(|r| r.date)
        .expect("thread has at least one message");
    let mut participants: Vec<Address> = Vec::new();
    let mut label_ids: Vec<LabelId> = Vec::new();
    let mut all_flags = 0;
    let mut message_count = 0i64;
    for row in visible() {
        message_count += 1;
        all_flags |= row.flags;
        if !participants.iter().any(|p| p.same_mailbox(&row.from_email)) {
            participants.push(Address {
                name: row.from_name.clone(),
                email: row.from_email.clone(),
            });
        }
        for label in &row.labels {
            if !label_ids.contains(label) {
                label_ids.push(label.clone());
            }
        }
    }
    let last_date = newest.date;
    let unread = all_flags & flags::UNREAD != 0;
    let starred = all_flags & flags::STARRED != 0;
    let important = all_flags & flags::IMPORTANT != 0;
    let has_attachments = all_flags & flags::ATTACHMENT != 0;
    let has_draft = all_flags & flags::DRAFT != 0;
    let participants_json = to_json(&participants);
    let label_ids_json = to_json(&label_ids);
    let fingerprint = format!(
        "{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}{}{}{}\u{1f}{}",
        first.subject,
        newest.snippet,
        participants_json,
        message_count,
        starred as u8,
        important as u8,
        has_attachments as u8,
        has_draft as u8,
        label_ids_json
    );

    // Search orders hits by the owning thread's date: keep every message's
    // copy current (a no-op range probe when nothing moved).
    conn.prepare_cached(
        "UPDATE messages SET thread_date = ?3
         WHERE account_id = ?1 AND thread_id = ?2 AND thread_date <> ?3",
    )?
    .execute(params![account.0, thread.as_str(), last_date])?;

    let index_same = old.as_ref().is_some_and(|o| {
        o.last_date == last_date && o.unread == unread && o.membership == membership
    });
    if index_same && old.as_ref().is_some_and(|o| o.fingerprint == fingerprint) {
        return Ok(Recomputed::Present);
    }

    if !index_same {
        // When only the label set changed, touch just the rows that differ;
        // a new date or unread state rewrites every row (the date is part
        // of the key and the unread counters of every label move).
        let key_same = old
            .as_ref()
            .is_some_and(|o| o.last_date == last_date && o.unread == unread);
        let (stale, fresh): (Vec<LabelId>, Vec<&LabelId>) = match &old {
            Some(o) if key_same => (
                o.membership
                    .iter()
                    .filter(|l| !membership.contains(l))
                    .cloned()
                    .collect(),
                membership
                    .iter()
                    .filter(|l| !o.membership.contains(l))
                    .collect(),
            ),
            Some(o) => (o.membership.clone(), membership.iter().collect()),
            None => (Vec::new(), membership.iter().collect()),
        };
        if let Some(o) = &old {
            remove_membership(conn, t, thread, &stale, o.last_date, o.unread)?;
        }
        let mut insert = conn.prepare_cached(
            "INSERT OR REPLACE INTO thread_labels (account_id, label_id, last_date, thread_id)
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        for label in fresh {
            insert.execute(params![
                account.0,
                label.as_str(),
                last_date,
                thread.as_str()
            ])?;
            let entry = t.counts.entry(label.clone()).or_insert((0, 0));
            entry.0 += 1;
            entry.1 += unread as i64;
            t.labels_changed.insert(label.clone());
        }
    }

    conn.prepare_cached(
        "INSERT OR REPLACE INTO threads (account_id, id, subject, snippet, participants,
             last_date, message_count, unread, starred, important, has_attachments, has_draft,
             label_ids, membership)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
    )?
    .execute(params![
        account.0,
        thread.as_str(),
        first.subject,
        newest.snippet,
        participants_json,
        last_date,
        message_count,
        unread,
        starred,
        important,
        has_attachments,
        has_draft,
        label_ids_json,
        to_json(&membership),
    ])?;
    Ok(Recomputed::Present)
}

fn remove_membership(
    conn: &Connection,
    t: &mut Tracker,
    thread: &ThreadId,
    labels: &[LabelId],
    last_date: i64,
    unread: bool,
) -> R<()> {
    let mut delete = conn.prepare_cached(
        "DELETE FROM thread_labels
         WHERE account_id = ?1 AND label_id = ?2 AND last_date = ?3 AND thread_id = ?4",
    )?;
    for label in labels {
        delete.execute(params![
            t.account.0,
            label.as_str(),
            last_date,
            thread.as_str()
        ])?;
        let entry = t.counts.entry(label.clone()).or_insert((0, 0));
        entry.0 -= 1;
        entry.1 -= unread as i64;
        t.labels_changed.insert(label.clone());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Contacts
// ---------------------------------------------------------------------------

fn record_contacts(conn: &Connection, t: &mut Tracker, rm: &RemoteMessage) -> R<()> {
    let m = &rm.message;
    if m.is_draft() {
        return Ok(());
    }
    let account = t.account;
    let own = t.own_email(conn)?.to_owned();
    let mut stmt = conn.prepare_cached(
        "INSERT INTO contacts (account_id, email, name, sent_count, received_count, last_seen)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (account_id, email) DO UPDATE SET
             sent_count = sent_count + excluded.sent_count,
             received_count = received_count + excluded.received_count,
             name = CASE
                 WHEN excluded.name IS NOT NULL AND excluded.last_seen >= contacts.last_seen
                     THEN excluded.name
                 ELSE COALESCE(contacts.name, excluded.name) END,
             last_seen = MAX(contacts.last_seen, excluded.last_seen)",
    )?;
    let mut bump = |address: &Address, sent: bool| -> R<()> {
        let email = address.email.trim().to_lowercase();
        if email.is_empty() || !email.contains('@') || email == own {
            return Ok(());
        }
        let name = address
            .name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty());
        stmt.execute(params![
            account.0,
            email,
            name,
            sent as i64,
            !sent as i64,
            m.date.0
        ])?;
        Ok(())
    };
    if m.is_sent() {
        for address in m.to.iter().chain(&m.cc).chain(&m.bcc) {
            bump(address, true)?;
        }
    } else {
        bump(&m.from, false)?;
    }
    Ok(())
}
