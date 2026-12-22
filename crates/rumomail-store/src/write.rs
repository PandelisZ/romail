//! The write path: message upserts, label deltas, and the derived data
//! (thread aggregates, label membership, counts, FTS rows, contacts) that is
//! recomputed for every touched thread inside the same transaction.

use std::collections::{BTreeMap, BTreeSet};

use rumomail_core::backend::RemoteMessage;
use rumomail_core::ids::{AccountId, HistoryId, LabelId, MessageId, ThreadId};
use rumomail_core::model::{Address, Attachment, MessageBody, clean_snippet, system_labels};
use rumomail_core::mutation::{LabelDelta, Mutation};
use rumomail_core::store::{ChangeSet, RemoteBatch};
use rusqlite::{Connection, OptionalExtension, params};

use crate::codec::{flags, from_json, label_flags, to_json};
use crate::db::R;
use crate::text;

/// **(A16)** The internal `thread_labels` membership behind
/// `MailboxView::Waiting`: threads whose newest visible message (drafts
/// aside) is the user's own (`SENT`, or from the account's address). Never a
/// real label id (the leading unit separator cannot be typed or synced), and
/// never reported in `ChangeSet::labels_changed`.
pub(crate) const WAITING: &str = "\u{1f}romail:waiting";

/// The membership of a channel's Inbox conversations (like [`WAITING`],
/// never a Gmail label).
pub(crate) fn channel_label(id: rumomail_core::ids::ChannelId) -> String {
    format!("\u{1f}romail:channel:{id}")
}

/// Collects what one write transaction touched and turns it into derived
/// data plus a [`ChangeSet`] at the end ([`Tracker::finish`]).
pub(crate) struct Tracker {
    account: AccountId,
    touched: BTreeSet<String>,
    added: Vec<MessageId>,
    /// Net `(total, unread)` change per label, flushed once.
    counts: BTreeMap<LabelId, (i64, i64)>,
    labels_changed: BTreeSet<LabelId>,
    /// Every address of the user (accounts and identities, `identity::Me`);
    /// loaded on first use so they are not recorded as contacts and count
    /// as "mine" for Waiting.
    own: Option<rumomail_core::identity::Me>,
    /// Ids of the account's `Romail/Snoozed` and `Romail/Muted` labels,
    /// looked up by name on first use.
    reserved: Option<Reserved>,
    /// The snooze label named by the mutation being applied; wins over the
    /// lookup by name (the label row may be created in the same breath).
    snooze_label_hint: Option<LabelId>,
}

/// The account's reserved labels, where they exist.
#[derive(Clone, Default)]
struct Reserved {
    snoozed: Option<LabelId>,
    muted: Option<LabelId>,
}

impl Tracker {
    pub(crate) fn new(account: AccountId) -> Self {
        Tracker {
            account,
            touched: BTreeSet::new(),
            added: Vec::new(),
            counts: BTreeMap::new(),
            labels_changed: BTreeSet::new(),
            own: None,
            reserved: None,
            snooze_label_hint: None,
        }
    }

    /// Tell the recompute which label means "snoozed" for this transaction
    /// (`Mutation::SnoozeThreads::label_id`).
    pub(crate) fn hint_snooze_label(&mut self, label: &LabelId) {
        self.snooze_label_hint = Some(label.clone());
    }

    fn reserved(&mut self, conn: &Connection) -> R<Reserved> {
        if self.reserved.is_none() {
            let [snoozed, muted] = crate::accounts::reserved_label_ids(conn, self.account)?;
            self.reserved = Some(Reserved {
                snoozed: self.snooze_label_hint.clone().or(snoozed),
                muted,
            });
        }
        Ok(self.reserved.clone().unwrap_or_default())
    }

    pub(crate) fn touch(&mut self, thread: &str) {
        if !self.touched.contains(thread) {
            self.touched.insert(thread.to_owned());
        }
    }

    pub(crate) fn is_touched(&self, thread: &str) -> bool {
        self.touched.contains(thread)
    }

    fn own(&mut self, conn: &Connection) -> R<&rumomail_core::identity::Me> {
        if self.own.is_none() {
            self.own = Some(crate::identities::me(conn)?);
        }
        Ok(self.own.get_or_insert_with(Default::default))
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
        changes.labels_changed = self
            .labels_changed
            .into_iter()
            .filter(|l| !l.as_str().starts_with('\u{1f}'))
            .collect();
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
    /// `serde_json(UnsubscribeInfo)`; `None` for ordinary mail.
    unsubscribe: Option<String>,
    /// `serde_json(Vec<String>)` of `Message::delivered_to`; `None` when
    /// empty.
    delivered_json: Option<String>,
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
            // Stored cleaned: no consumer should see the quoted "On … wrote:"
            // header of the mail a reply answers.
            snippet: clean_snippet(&m.snippet).to_owned(),
            date: m.date.0,
            label_ids: to_json(&m.label_ids),
            size_estimate: m.size_estimate.min(i64::MAX as u64) as i64,
            rfc822_message_id: m.rfc822_message_id.clone(),
            in_reply_to: m.in_reply_to.clone(),
            references_json: to_json(&m.references),
            history_id: m.history_id.map(|h| h.0 as i64),
            unsubscribe: m.unsubscribe.as_ref().map(to_json),
            delivered_json: (!m.delivered_to.is_empty()).then(|| to_json(&m.delivered_to)),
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
                rfc822_message_id, in_reply_to, references_json, history_id, flags, has_body,
                unsubscribe, delivered_json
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
                    unsubscribe: r.get(19)?,
                    delivered_json: r.get(20)?,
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
                 flags, thread_date, unsubscribe, delivered_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                     ?17, ?18, ?19, ?12, ?20, ?21)",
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
            cols.unsubscribe,
            cols.delivered_json,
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
                body: text::body_index_text(&cols.snippet, rm.body.as_ref()),
                filenames,
            },
        )?;
        let source = ContactSource {
            from: &m.from,
            to: &m.to,
            cc: &m.cc,
            bcc: &m.bcc,
            flags: label_bits,
            date: m.date.0,
        };
        record_contacts(conn, t, &source, 1)?;
        t.added.push(m.id.clone());
        t.touch(&cols.thread_id);
        return Ok(());
    };

    let mut changed = false;
    let mut reindex = false;
    // A copy fetched without the envelope headers keeps what was recorded.
    let mut cols = cols;
    if cols.delivered_json.is_none() {
        cols.delivered_json = old.cols.delivered_json.clone();
    }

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
        // Whom the message counts for follows its addresses and its
        // sent/draft state: take the old contribution out before the row
        // changes, put the new one in after.
        let recount = cols.from_name != old.cols.from_name
            || cols.from_email != old.cols.from_email
            || cols.to_json != old.cols.to_json
            || cols.cc_json != old.cols.cc_json
            || cols.bcc_json != old.cols.bcc_json
            || (new_flags ^ old.flags) & CONTACT_FLAGS != 0;
        if recount {
            count_stored_message(conn, t, old.rowid, None, -1)?;
        }
        conn.prepare_cached(
            "UPDATE messages SET thread_id = ?2, from_name = ?3, from_email = ?4, to_json = ?5,
                 cc_json = ?6, bcc_json = ?7, reply_to_json = ?8, subject = ?9, snippet = ?10,
                 date = ?11, label_ids = ?12, size_estimate = ?13, rfc822_message_id = ?14,
                 in_reply_to = ?15, references_json = ?16, history_id = ?17, flags = ?18,
                 unsubscribe = ?19, delivered_json = ?20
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
            cols.unsubscribe,
            cols.delivered_json,
        ])?;
        if recount {
            count_stored_message(conn, t, old.rowid, None, 1)?;
        }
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

pub(crate) fn delete_message_row(conn: &Connection, t: &mut Tracker, rowid: i64) -> R<()> {
    forget_contacts(conn, t, rowid)?;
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
        delete_message_row(conn, t, rowid)?;
        t.touch(&thread);
    }
    Ok(())
}

/// `(rowid, id)` of every message of a thread.
pub(crate) fn thread_message_ids(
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
    t: &mut Tracker,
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
    recount_contacts(conn, t, rowid, old_flags, new_flags)?;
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
        changed |= apply_delta_row(conn, t, rowid, &labels, old_flags, delta)?;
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
    if apply_delta_row(conn, t, rowid, &labels, old_flags, delta)? {
        t.touch(&thread);
    }
    Ok(())
}

/// Make a cached message's labels exactly `labels` (`RemoteBatch::label_sets`:
/// a backend that reports complete label state, such as IMAP). Unknown ids
/// are ignored; duplicates in `labels` are dropped.
fn set_message_labels(conn: &Connection, t: &mut Tracker, id: &str, labels: &[LabelId]) -> R<()> {
    let found: Option<(i64, String, String, i64)> = conn
        .prepare_cached(
            "SELECT rowid, thread_id, label_ids, flags FROM messages
             WHERE account_id = ?1 AND id = ?2",
        )?
        .query_row(params![t.account.0, id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .optional()?;
    let Some((rowid, thread, old_json, old_flags)) = found else {
        return Ok(());
    };
    let mut wanted: Vec<LabelId> = Vec::with_capacity(labels.len());
    for label in labels {
        if !wanted.contains(label) {
            wanted.push(label.clone());
        }
    }
    let old: Vec<LabelId> = from_json(&old_json);
    // Order is not part of a label set: compare as sets so a server that
    // lists the same labels differently does not cause a rewrite.
    let same = old.len() == wanted.len() && old.iter().all(|l| wanted.contains(l));
    if same {
        return Ok(());
    }
    let new_flags = label_flags(&wanted) | (old_flags & flags::ATTACHMENT);
    conn.prepare_cached("UPDATE messages SET label_ids = ?2, flags = ?3 WHERE rowid = ?1")?
        .execute(params![rowid, to_json(&wanted), new_flags])?;
    recount_contacts(conn, t, rowid, old_flags, new_flags)?;
    t.touch(&thread);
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

    for thread in &batch.threads {
        // The cached message set is replaced: drop what the server no longer
        // has, except local messages that are not sent yet.
        let existing = thread_message_ids(conn, account, thread.id.as_str())?;
        for (rowid, id) in existing {
            let keep = id.starts_with(rumomail_core::ids::LOCAL_ID_PREFIX)
                || thread.messages.iter().any(|m| m.message.id.as_str() == id);
            if !keep {
                delete_message_row(conn, &mut t, rowid)?;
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
    for (id, labels) in &batch.label_sets {
        set_message_labels(conn, &mut t, id.as_str(), labels)?;
    }
    for (id, delta) in &batch.label_changes {
        apply_delta_to_message(conn, &mut t, id.as_str(), delta, false)?;
    }
    for id in &batch.deleted_messages {
        delete_message(conn, &mut t, id.as_str())?;
    }
    for thread in &batch.deleted_threads {
        for (rowid, _) in thread_message_ids(conn, account, thread.as_str())? {
            delete_message_row(conn, &mut t, rowid)?;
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

pub(crate) enum Recomputed {
    /// The thread exists after the recompute.
    Present,
    /// It existed and has no messages left.
    Removed,
    /// It was not in the cache and still is not.
    Absent,
}

struct OldThread {
    /// The key its `thread_labels` rows are stored under.
    sort_date: i64,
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

/// The `thread_local` row of a thread: `(snoozed_until, snoozed_at,
/// resurfaced_at)`.
type LocalRow = (Option<i64>, Option<i64>, Option<i64>);

fn load_thread_local(conn: &Connection, account: AccountId, thread: &str) -> R<Option<LocalRow>> {
    Ok(conn
        .prepare_cached(
            "SELECT snoozed_until, snoozed_at, resurfaced_at FROM thread_local
             WHERE account_id = ?1 AND thread_id = ?2",
        )?
        .query_row(params![account.0, thread], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()?)
}

/// Write (or, when nothing is left to remember, delete) a thread's
/// `thread_local` row.
pub(crate) fn store_thread_local(
    conn: &Connection,
    account: AccountId,
    thread: &str,
    row: LocalRow,
) -> R<()> {
    let (snoozed_until, snoozed_at, resurfaced_at) = row;
    if snoozed_until.is_none() && resurfaced_at.is_none() {
        conn.prepare_cached("DELETE FROM thread_local WHERE account_id = ?1 AND thread_id = ?2")?
            .execute(params![account.0, thread])?;
    } else {
        conn.prepare_cached(
            "INSERT INTO thread_local
                 (account_id, thread_id, snoozed_until, snoozed_at, resurfaced_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (account_id, thread_id) DO UPDATE SET
                 snoozed_until = excluded.snoozed_until,
                 snoozed_at = excluded.snoozed_at,
                 resurfaced_at = excluded.resurfaced_at",
        )?
        .execute(params![
            account.0,
            thread,
            snoozed_until,
            snoozed_until.and(snoozed_at),
            resurfaced_at
        ])?;
    }
    Ok(())
}

pub(crate) fn recompute_thread(
    conn: &Connection,
    t: &mut Tracker,
    thread: &ThreadId,
) -> R<Recomputed> {
    let account = t.account;
    let old: Option<OldThread> = conn
        .prepare_cached(
            "SELECT sort_date, unread, membership,
                    subject || char(31) || snippet || char(31) || participants || char(31) ||
                    message_count || char(31) || starred || important || has_attachments ||
                    has_draft || muted || char(31) || label_ids || char(31) || last_date ||
                    char(31) || COALESCE(snoozed_until, '') || char(31) ||
                    COALESCE(resurfaced_at, '')
             FROM threads WHERE account_id = ?1 AND id = ?2",
        )?
        .query_row(params![account.0, thread.as_str()], |r| {
            Ok(OldThread {
                sort_date: r.get(0)?,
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
        // The server no longer has the thread: nothing is left to wake or to
        // sort. (`clear_mailbox` does not come through here, which is how
        // wake times survive a full resync.)
        for table in ["thread_local", "channel_threads"] {
            conn.prepare_cached(&format!(
                "DELETE FROM {table} WHERE account_id = ?1 AND thread_id = ?2"
            ))?
            .execute(params![account.0, thread.as_str()])?;
        }
        let Some(old) = old else {
            return Ok(Recomputed::Absent);
        };
        remove_membership(conn, t, thread, &old.membership, old.sort_date, old.unread)?;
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
    // A16: waiting for a reply when the newest visible message that is not
    // a draft is the user's own.
    let newest_real = rows
        .iter()
        .filter(|r| r.flags & (hidden | flags::DRAFT) == 0)
        .max_by_key(|r| r.date);
    if let Some(newest) = newest_real {
        let own = t.own(conn)?;
        let mine = newest.flags & flags::SENT != 0 || own.is_me(&newest.from_email);
        if mine {
            membership.insert(LabelId::new(WAITING));
        }
    }
    // A channel lists the Inbox conversations filed in it.
    if membership.contains(&LabelId::new(system_labels::INBOX))
        && let Some(channel) = crate::channels::channel_of(conn, account, thread.as_str())?
    {
        membership.insert(LabelId::new(channel_label(channel)));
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

    // What only this Mac knows about the thread, reconciled with what the
    // labels now say.
    let reserved = t.reserved(conn)?;
    let muted = reserved
        .muted
        .as_ref()
        .is_some_and(|id| label_ids.contains(id));
    let stored_local = load_thread_local(conn, account, thread.as_str())?;
    let (mut snoozed_until, snoozed_at, mut resurfaced_at) = stored_local.unwrap_or_default();
    if snoozed_until.is_some() {
        // Un-snoozed in another client (label removed, or moved back to the
        // Inbox) or thrown away: the wake time has nothing left to do.
        let carries_label = reserved
            .snoozed
            .as_ref()
            .is_some_and(|id| label_ids.contains(id));
        let in_inbox = all_flags & flags::INBOX != 0;
        if !carries_label || in_inbox || !any_visible {
            snoozed_until = None;
        }
    }
    if resurfaced_at.is_some_and(|at| at <= last_date) {
        // A newer message arrived: the thread sorts by it again.
        resurfaced_at = None;
    }
    let local = (snoozed_until, snoozed_at, resurfaced_at);
    if stored_local.is_some_and(|stored| stored != local) {
        store_thread_local(conn, account, thread.as_str(), local)?;
    }
    let sort_date = resurfaced_at.map_or(last_date, |at| at.max(last_date));

    let participants_json = to_json(&participants);
    let label_ids_json = to_json(&label_ids);
    let optional = |value: Option<i64>| value.map(|v| v.to_string()).unwrap_or_default();
    let fingerprint = format!(
        "{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}{}{}{}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}",
        first.subject,
        newest.snippet,
        participants_json,
        message_count,
        starred as u8,
        important as u8,
        has_attachments as u8,
        has_draft as u8,
        muted as u8,
        label_ids_json,
        last_date,
        optional(snoozed_until),
        optional(resurfaced_at),
    );

    // Search orders hits by the owning thread's sort date: keep every
    // message's copy current (a no-op range probe when nothing moved).
    conn.prepare_cached(
        "UPDATE messages SET thread_date = ?3
         WHERE account_id = ?1 AND thread_id = ?2 AND thread_date <> ?3",
    )?
    .execute(params![account.0, thread.as_str(), sort_date])?;

    let index_same = old.as_ref().is_some_and(|o| {
        o.sort_date == sort_date && o.unread == unread && o.membership == membership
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
            .is_some_and(|o| o.sort_date == sort_date && o.unread == unread);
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
            remove_membership(conn, t, thread, &stale, o.sort_date, o.unread)?;
        }
        let mut insert = conn.prepare_cached(
            "INSERT OR REPLACE INTO thread_labels (account_id, label_id, last_date, thread_id)
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        for label in fresh {
            insert.execute(params![
                account.0,
                label.as_str(),
                sort_date,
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
             label_ids, membership, sort_date, snoozed_until, resurfaced_at, muted)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                 ?18)",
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
        sort_date,
        snoozed_until,
        resurfaced_at,
        muted,
    ])?;
    Ok(Recomputed::Present)
}

/// Delete a thread's `thread_labels` rows for `labels`; `sort_date` is the
/// key they were stored under.
fn remove_membership(
    conn: &Connection,
    t: &mut Tracker,
    thread: &ThreadId,
    labels: &[LabelId],
    sort_date: i64,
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
            sort_date,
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

/// The fields of a message that decide which contacts it counts towards.
struct ContactSource<'a> {
    from: &'a Address,
    to: &'a [Address],
    cc: &'a [Address],
    bcc: &'a [Address],
    /// `messages.flags` (only the `DRAFT` and `SENT` bits matter).
    flags: i64,
    date: i64,
}

/// The flag bits that decide whom a message counts for.
const CONTACT_FLAGS: i64 = flags::SENT | flags::DRAFT | flags::TRASH | flags::SPAM;

/// Count a message towards its correspondents (`sign = 1`, on first insert)
/// or take it out again (`sign = -1`, when the message leaves the cache),
/// so the table always describes the cached mail: a prune followed by a
/// backfill, or a full resync, does not count anything twice.
///
/// Sent mail counts for each recipient (`sent_count`), anything else for its
/// sender (`received_count`); drafts and the account's own address count for
/// nobody.
fn record_contacts(
    conn: &Connection,
    t: &mut Tracker,
    source: &ContactSource<'_>,
    sign: i64,
) -> R<()> {
    // Drafts count for nobody, and neither does mail in Spam or Trash (A25:
    // an address seen only there is never suggested).
    if source.flags & (flags::DRAFT | flags::TRASH | flags::SPAM) != 0 {
        return Ok(());
    }
    let account = t.account;
    let own = t.own(conn)?;
    let mut add = conn.prepare_cached(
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
    let mut remove = conn.prepare_cached(
        "UPDATE contacts SET sent_count = MAX(sent_count - ?3, 0),
                             received_count = MAX(received_count - ?4, 0)
         WHERE account_id = ?1 AND email = ?2",
    )?;
    let mut drop_unused = conn.prepare_cached(
        "DELETE FROM contacts
         WHERE account_id = ?1 AND email = ?2 AND sent_count = 0 AND received_count = 0",
    )?;
    let mut bump = |address: &Address, sent: bool| -> R<()> {
        let email = address.email.trim().to_lowercase();
        if email.is_empty() || !email.contains('@') || own.is_me(&email) {
            return Ok(());
        }
        if sign > 0 {
            let name = address
                .name
                .as_deref()
                .map(str::trim)
                .filter(|n| !n.is_empty());
            add.execute(params![
                account.0,
                email,
                name,
                sent as i64,
                !sent as i64,
                source.date
            ])?;
        } else {
            remove.execute(params![account.0, email, sent as i64, !sent as i64])?;
            drop_unused.execute(params![account.0, email])?;
        }
        Ok(())
    };
    if source.flags & flags::SENT != 0 {
        for address in source.to.iter().chain(source.cc).chain(source.bcc) {
            bump(address, true)?;
        }
    } else {
        bump(source.from, false)?;
    }
    Ok(())
}

/// Take the message `rowid` out of the contact counts (it is about to be
/// deleted).
fn forget_contacts(conn: &Connection, t: &mut Tracker, rowid: i64) -> R<()> {
    count_stored_message(conn, t, rowid, None, -1)
}

/// A message's `SENT`/`DRAFT`/`TRASH`/`SPAM` state decides whom it counts
/// for. When a label change moves one of those bits, move the message's
/// contribution with it.
fn recount_contacts(
    conn: &Connection,
    t: &mut Tracker,
    rowid: i64,
    old_flags: i64,
    new_flags: i64,
) -> R<()> {
    if (old_flags ^ new_flags) & CONTACT_FLAGS == 0 {
        return Ok(());
    }
    count_stored_message(conn, t, rowid, Some(old_flags), -1)?;
    count_stored_message(conn, t, rowid, Some(new_flags), 1)
}

/// Add (`sign = 1`) or remove (`sign = -1`) the stored message `rowid`
/// to/from the contact counts, as if its flags were `flags_as` (default:
/// the stored flags).
pub(crate) fn count_stored_message(
    conn: &Connection,
    t: &mut Tracker,
    rowid: i64,
    flags_as: Option<i64>,
    sign: i64,
) -> R<()> {
    let row = conn
        .prepare_cached(
            "SELECT from_name, from_email, to_json, cc_json, bcc_json, flags, date
             FROM messages WHERE rowid = ?1",
        )?
        .query_row([rowid], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, i64>(6)?,
            ))
        })
        .optional()?;
    let Some((from_name, from_email, to, cc, bcc, stored_flags, date)) = row else {
        return Ok(());
    };
    let flags = flags_as.unwrap_or(stored_flags);
    let from = Address {
        name: from_name,
        email: from_email,
    };
    let to: Vec<Address> = from_json(&to);
    let cc: Vec<Address> = from_json(&cc);
    let bcc: Vec<Address> = from_json(&bcc);
    record_contacts(
        conn,
        t,
        &ContactSource {
            from: &from,
            to: &to,
            cc: &cc,
            bcc: &bcc,
            flags,
            date,
        },
        sign,
    )
}
