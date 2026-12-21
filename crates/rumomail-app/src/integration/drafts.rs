//! Continuing a draft that was not written in this RumoMail install.
//!
//! A draft made in another client (or on another Mac) reaches the cache as a
//! message labelled `DRAFT`; the composer edits [`Draft`] rows. Adopting a
//! server draft builds such a row *under Gmail's draft id*, so saving it
//! updates that draft (`drafts.update`) and sending it removes it: no
//! duplicate is left behind in Drafts.
//!
//! IMAP accounts have no draft API: the draft is the conversation's newest
//! `\\Draft` message, adopted under its message id (what the IMAP backend
//! replaces and deletes drafts by).
//!
//! **[network]** `drafts.list` and `drafts.get` (Gmail) or the thread's
//! bodies (IMAP); call off the UI thread.

use super::backend::Backend;
use rumomail_core::account::ConnectionKind;
use rumomail_core::backend::RemoteMessage;
use rumomail_core::query::AccountScope;
use rumomail_core::service::MailService;
use rumomail_core::store::MailStore;
use rumomail_core::{
    CancelToken, ComposeMode, Draft, DraftAttachment, DraftId, Result, ThreadKey, Timestamp,
    system_labels,
};

/// Split what the user wrote from a trailing quoted original: the quote
/// starts at an "On … wrote:" line followed only by `>` lines (or at the
/// first line of a trailing run of `>` lines).
pub fn split_quoted(text: &str) -> (String, Option<String>) {
    let lines: Vec<&str> = text.lines().collect();
    let is_quote = |line: &str| line.trim_start().starts_with('>');
    // The trailing run of quoted (or blank) lines.
    let mut start = lines.len();
    while start > 0 && (is_quote(lines[start - 1]) || lines[start - 1].trim().is_empty()) {
        start -= 1;
    }
    // Skip blank lines the run began with; it must contain a quoted line.
    while start < lines.len() && lines[start].trim().is_empty() {
        start += 1;
    }
    if start >= lines.len() {
        return (text.trim_end().to_owned(), None);
    }
    // An attribution line right above belongs to the quote.
    let mut above = start;
    while above > 0 && lines[above - 1].trim().is_empty() {
        above -= 1;
    }
    if above > 0 {
        let line = lines[above - 1].trim().to_lowercase();
        if line.ends_with("wrote:") || line.starts_with("---------- forwarded message") {
            start = above - 1;
        }
    }
    let body = lines[..start].join("\n").trim_end().to_owned();
    let quoted = lines[start..].join("\n").trim_end().to_owned();
    (body, (!quoted.is_empty()).then_some(quoted))
}

/// The editable form of a draft message. `text` is its body as plain text;
/// `in_conversation` says whether its thread holds other messages (only then
/// is it sent into that thread).
pub fn draft_from_message(
    id: DraftId,
    remote: &RemoteMessage,
    text: &str,
    in_conversation: bool,
) -> Draft {
    let message = &remote.message;
    let mut draft = Draft::new(id, message.account_id);
    let is_reply = message.in_reply_to.is_some() || !message.references.is_empty();
    draft.mode = if is_reply {
        ComposeMode::Reply
    } else {
        ComposeMode::New
    };
    draft.thread_id = in_conversation.then(|| message.thread_id.clone());
    draft.in_reply_to = message.in_reply_to.clone();
    draft.references = message.references.clone();
    draft.to = message.to.clone();
    draft.cc = message.cc.clone();
    draft.bcc = message.bcc.clone();
    draft.subject = message.subject.clone();
    let (body, quoted) = if is_reply {
        split_quoted(text)
    } else {
        (text.trim_end().to_owned(), None)
    };
    draft.body = body;
    draft.quoted = quoted;
    draft.created_at = message.date;
    draft.updated_at = Timestamp::now();
    draft
}

impl Backend {
    /// The draft to continue for a conversation opened in Drafts: the local
    /// one when there is one, else the Gmail draft of that thread, fetched
    /// and stored locally under Gmail's id. `None` when the thread has no
    /// draft any more.
    pub fn adopt_server_draft(&self, key: &ThreadKey) -> Result<Option<Draft>> {
        let account = key.account_id;
        let local = self
            .store
            .list_drafts(AccountScope::One(account))?
            .into_iter()
            .filter(|draft| draft.thread_id.as_ref() == Some(&key.thread_id))
            .max_by_key(|draft| draft.updated_at);
        if let Some(draft) = local {
            return Ok(Some(draft));
        }
        let gmail_api = self
            .store
            .get_account(account)?
            .is_some_and(|record| record.connection.kind() == ConnectionKind::GmailApi);
        let (id, remote) = if gmail_api {
            let client = self.service.client(account)?;
            // A thread can hold several drafts; continue the newest.
            let Some(entry) = client
                .list_drafts()?
                .into_iter()
                .rfind(|entry| entry.thread_id == key.thread_id)
            else {
                return Ok(None);
            };
            // Written here before (a new message has no thread until uploaded).
            if let Some(draft) = self.store.get_draft(account, &entry.id)? {
                return Ok(Some(draft));
            }
            let remote = client.get_draft(&entry.id)?;
            (entry.id, remote)
        } else {
            // IMAP: a draft is a `\Draft` message in the Drafts folder, and
            // its id there is the message's own id (`save_draft` replaces
            // it by that id), so the conversation's newest draft copy is
            // the one to continue.
            let Some((id, remote)) = self.imap_draft(key)? else {
                return Ok(None);
            };
            // Adopted before: continue that copy.
            if let Some(draft) = self.store.get_draft(account, &id)? {
                return Ok(Some(draft));
            }
            (id, remote)
        };
        let entry_id = id;
        let text = match &remote.body {
            Some(body) => match body.plain.as_deref() {
                Some(plain) if !plain.trim().is_empty() => plain.replace("\r\n", "\n"),
                _ => self.service.render_body(body).to_plain_text(),
            },
            None => String::new(),
        };
        let in_conversation = self
            .store
            .get_thread_summaries(std::slice::from_ref(key))?
            .first()
            .is_some_and(|thread| thread.message_count > 1);
        let mut draft = draft_from_message(entry_id, &remote, &text, in_conversation);
        // Files attached elsewhere come along: they are downloaded once and
        // attached from the cache, so saving or sending does not drop them.
        let cancel = CancelToken::new();
        for attachment in remote.message.attachments.iter().filter(|a| !a.inline) {
            let path = self.service.fetch_attachment(
                account,
                &remote.message.id,
                &attachment.part_id,
                &cancel,
            )?;
            draft.attachments.push(DraftAttachment {
                path,
                filename: attachment.filename.clone(),
                mime_type: attachment.mime_type.clone(),
                size: attachment.size,
            });
        }
        // Straight into the store: nothing changed yet, so nothing to upload.
        self.store.save_draft(&draft)?;
        Ok(Some(draft))
    }

    /// The newest `DRAFT` message of `key`'s conversation with its body,
    /// under the id the provider keeps drafts by (IMAP and other
    /// non-Gmail-API accounts). `None` when the conversation has none.
    fn imap_draft(&self, key: &ThreadKey) -> Result<Option<(DraftId, RemoteMessage)>> {
        let thread = self.service.load_thread(key)?;
        let Some(found) = thread
            .messages
            .into_iter()
            .filter(|m| m.message.has_label(system_labels::DRAFT))
            .max_by_key(|m| m.message.date)
        else {
            return Ok(None);
        };
        let id = DraftId::new(found.message.id.as_str());
        Ok(Some((
            id,
            RemoteMessage {
                message: found.message,
                body: found.body,
                attachments_known: true,
            },
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumomail_core::{AccountId, Address, LabelId, Message, MessageBody, MessageId, ThreadId};

    fn remote(in_reply_to: Option<&str>) -> RemoteMessage {
        RemoteMessage {
            message: Message {
                unsubscribe: None,
                delivered_to: Vec::new(),
                account_id: AccountId(3),
                id: MessageId::new("m9"),
                thread_id: ThreadId::new("t9"),
                from: Address::new("Me", "me@example.com"),
                to: vec![Address::bare("tom@example.org")],
                cc: vec![Address::bare("cc@example.org")],
                bcc: vec![Address::bare("bcc@example.org")],
                reply_to: Vec::new(),
                subject: "Re: Dinner".into(),
                snippet: String::new(),
                date: Timestamp::from_millis(1_770_000_000_000),
                label_ids: vec![LabelId::new("DRAFT")],
                size_estimate: 0,
                rfc822_message_id: None,
                in_reply_to: in_reply_to.map(str::to_owned),
                references: in_reply_to.map(str::to_owned).into_iter().collect(),
                attachments: Vec::new(),
                history_id: None,
            },
            body: Some(MessageBody {
                plain: Some("x".into()),
                html: None,
            }),
            attachments_known: true,
        }
    }

    #[test]
    fn a_trailing_quote_is_split_off_with_its_attribution() {
        let text = "Saturday works!\n\nShall I book?\n\nOn Mon, 14 Dec 2026, Tom wrote:\n> Dinner?\n>\n> Tom\n";
        let (body, quoted) = split_quoted(text);
        assert_eq!(body, "Saturday works!\n\nShall I book?");
        assert_eq!(
            quoted.as_deref(),
            Some("On Mon, 14 Dec 2026, Tom wrote:\n> Dinner?\n>\n> Tom")
        );
        // No attribution: the quote starts at its first line.
        let (body, quoted) = split_quoted("ok\n> a\n> b");
        assert_eq!((body.as_str(), quoted.as_deref()), ("ok", Some("> a\n> b")));
        // A quote in the middle is the user's own text.
        let (body, quoted) = split_quoted("> you said\nand I answer");
        assert_eq!(body, "> you said\nand I answer");
        assert_eq!(quoted, None);
        assert_eq!(split_quoted("plain\n\n"), ("plain".to_owned(), None));
        assert_eq!(split_quoted(""), (String::new(), None));
    }

    #[test]
    fn a_draft_message_becomes_an_editable_draft_under_gmails_id() {
        let reply = draft_from_message(
            DraftId::new("r123"),
            &remote(Some("<a@example.org>")),
            "Yes.\n\nOn Mon, Tom wrote:\n> Dinner?",
            true,
        );
        assert_eq!(reply.id, DraftId::new("r123"));
        assert!(!reply.id.is_local(), "saving updates the Gmail draft");
        assert_eq!(reply.account_id, AccountId(3));
        assert_eq!(reply.mode, ComposeMode::Reply);
        assert_eq!(reply.thread_id, Some(ThreadId::new("t9")));
        assert_eq!(reply.in_reply_to.as_deref(), Some("<a@example.org>"));
        assert_eq!(reply.to, vec![Address::bare("tom@example.org")]);
        assert_eq!(reply.cc.len(), 1);
        assert_eq!(reply.bcc.len(), 1);
        assert_eq!(reply.subject, "Re: Dinner");
        assert_eq!(reply.body, "Yes.");
        assert_eq!(
            reply.quoted.as_deref(),
            Some("On Mon, Tom wrote:\n> Dinner?")
        );

        // A new message: no thread to send into, text kept whole.
        let new = draft_from_message(
            DraftId::new("r5"),
            &remote(None),
            "Hi\n> not a quote",
            false,
        );
        assert_eq!(new.mode, ComposeMode::New);
        assert_eq!(new.thread_id, None);
        assert_eq!(new.body, "Hi\n> not a quote");
        assert_eq!(new.quoted, None);
    }
}
