//! The sync side of [`ImapBackend`]: the cursor, incremental changes
//! (QRESYNC, CONDSTORE-only and bare fallbacks), and listing thread ids
//! newest-first for the initial sync, the backfill and server search.

use crate::backend::{Ctx, ImapBackend, Op, OpError, Row};
use crate::conn::Conn;
use crate::cursor::{ImapCursor, MailboxPosition};
use crate::folders::{Folder, Folders, Role};
use crate::proto::{Cmd, Untagged, ranges_contain, seqsets, utf7_encode};
use rumomail_core::account::SyncCursor;
use rumomail_core::backend::{ChangePage, HistoryChange, ListThreadsRequest, ThreadIdPage};
use rumomail_core::ids::{MessageId, ThreadId};
use rumomail_core::model::system_labels as sys;
use rumomail_core::{Error, Result};
use std::collections::HashSet;
use std::sync::Arc;

/// What one sync found, before it is ordered into a page.
#[derive(Default)]
struct Found {
    deleted: Vec<(MessageId, ThreadId)>,
    added: Vec<Row>,
    replaced: Vec<Row>,
}

/// One term of a `UID SEARCH`.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Key {
    Raw(String),
    Text(String),
}

/// Which mailboxes a listing walks, and what it searches for in them.
struct Plan {
    mailboxes: Vec<String>,
    keys: Vec<Key>,
}

impl ImapBackend {
    // ----- cursor ------------------------------------------------------------

    pub(crate) fn current_cursor_impl(&self) -> Result<SyncCursor> {
        self.with_conn(None, |conn| {
            let folders = self.folder_list(conn, true)?;
            // A cursor is taken when a mailbox is synced from scratch:
            // whatever the index held describes a cache that is being
            // rebuilt.
            {
                let mut index = self.index.lock();
                for name in index.mailbox_names() {
                    index.forget(&name);
                }
            }
            let mut positions = Vec::new();
            for folder in folders.sync_set() {
                let selected = if folders.gmail {
                    match &conn.selected {
                        // STATUS on the selected mailbox is discouraged
                        // (RFC 3501 6.3.10); selecting again gives the same.
                        Some(s) if s.name == folder.name => conn.select(&folder.name, None)?.0,
                        _ => conn.status(&folder.name)?,
                    }
                } else {
                    // Without Gmail's thread ids a conversation is found
                    // through the index (thread root -> messages), so the
                    // index has to know every message from the start.
                    let (selected, _) = conn.select(&folder.name, None)?;
                    if selected.exists > 0 {
                        let ctx = Ctx {
                            folders: &folders,
                            folder,
                            uid_validity: selected.uid_validity,
                        };
                        self.light_rows(conn, ctx, "1:*", "")?;
                    }
                    selected
                };
                self.note_count(&folder.name, selected.exists);
                self.index
                    .lock()
                    .set_authoritative(&folder.name, selected.uid_validity);
                positions.push(MailboxPosition {
                    mailbox: folder.name.clone(),
                    uid_validity: selected.uid_validity,
                    highest_modseq: selected.highest_modseq,
                    uid_next: selected.uid_next,
                    exists: selected.exists,
                });
            }
            let mut index = self.index.lock();
            let generation = index.generation();
            index.flush();
            Ok(ImapCursor::new(positions, generation).encode())
        })
    }

    // ----- incremental sync --------------------------------------------------

    pub(crate) fn changes_since_impl(&self, cursor: &SyncCursor) -> Result<ChangePage> {
        let old = ImapCursor::decode(cursor).ok_or(Error::HistoryExpired)?;
        self.with_conn(None, |conn| {
            let folders = self.folder_list(conn, true)?;
            // The engine holds a cursor of generation `old.generation`, so
            // it has applied every removal reported up to there.
            self.index.lock().purge_committed(old.generation);
            let mut found = Found::default();
            let mut new_generation: Option<u64> = None;
            let mut positions = Vec::new();
            for folder in folders.sync_set() {
                let position = self.mailbox_changes(
                    conn,
                    &folders,
                    folder,
                    old.position(&folder.name),
                    old.generation,
                    &mut new_generation,
                    &mut found,
                )?;
                positions.push(position);
            }
            // Folders that no longer exist: everything in them is gone.
            for position in &old.mailboxes {
                if folders
                    .sync_set()
                    .iter()
                    .any(|f| f.name == position.mailbox)
                {
                    continue;
                }
                let mut index = self.index.lock();
                let uids: Vec<u32> = index
                    .get(&position.mailbox)
                    .map(|m| m.live().map(|(uid, _)| uid).collect())
                    .unwrap_or_default();
                for uid in uids {
                    let generation = *new_generation
                        .get_or_insert_with(|| index.next_generation(old.generation));
                    index.mark_gone(&position.mailbox, uid, generation);
                }
                drop(index);
                let ghost = Folder {
                    name: position.mailbox.clone(),
                    role: Role::Other,
                    selectable: false,
                    id: crate::folders::folder_id(&position.mailbox),
                };
                self.pending_removals(
                    &folders,
                    &ghost,
                    position.uid_validity,
                    old.generation,
                    &mut found,
                );
            }

            let generation = {
                let mut index = self.index.lock();
                let generation = new_generation.unwrap_or(old.generation.max(index.generation()));
                // Durable before the engine can commit the cursor.
                index.flush();
                generation
            };

            // Removals first: a message that left one mailbox and appeared
            // in another (Gmail: moved to Trash) is reported as removed and
            // then as added, which the engine resolves to "fetch it".
            let appeared: HashSet<&MessageId> = found
                .added
                .iter()
                .chain(&found.replaced)
                .map(|r| &r.message_id)
                .collect();
            let mut changes = Vec::new();
            for (message_id, thread_id) in &found.deleted {
                if !appeared.contains(message_id) {
                    changes.push(HistoryChange::MessageDeleted {
                        message_id: message_id.clone(),
                        thread_id: thread_id.clone(),
                    });
                }
            }
            let added: HashSet<&MessageId> = found.added.iter().map(|r| &r.message_id).collect();
            for row in &found.added {
                changes.push(HistoryChange::MessageAdded {
                    message_id: row.message_id.clone(),
                    thread_id: row.thread_id.clone(),
                });
            }
            for row in &found.replaced {
                if !added.contains(&row.message_id) {
                    changes.push(HistoryChange::LabelsReplaced {
                        message_id: row.message_id.clone(),
                        thread_id: row.thread_id.clone(),
                        label_ids: row.labels.clone(),
                    });
                }
            }
            Ok(ChangePage {
                changes,
                next_page_token: None,
                cursor: ImapCursor::new(positions, generation).encode(),
            })
        })
    }

    /// Removals of `folder` the engine has not committed yet.
    fn pending_removals(
        &self,
        folders: &Folders,
        folder: &Folder,
        uid_validity: u32,
        committed: u64,
        found: &mut Found,
    ) {
        let index = self.index.lock();
        let Some(mailbox) = index.get(&folder.name) else {
            return;
        };
        for (uid, entry) in &mailbox.entries {
            if entry.gone > committed {
                found
                    .deleted
                    .push(Self::entry_ids(folders, folder, uid_validity, *uid, entry));
            }
        }
    }

    /// What changed in one mailbox since `old`; its new position.
    #[allow(clippy::too_many_arguments)]
    fn mailbox_changes(
        &self,
        conn: &mut Conn,
        folders: &Folders,
        folder: &Folder,
        old: Option<&MailboxPosition>,
        committed: u64,
        new_generation: &mut Option<u64>,
        found: &mut Found,
    ) -> Op<MailboxPosition> {
        let name = &folder.name;
        let expired = |backend: &Self| -> OpError {
            // Every UID we knew means nothing now.
            backend.index.lock().forget(name);
            OpError::Core(Error::HistoryExpired)
        };

        // A mailbox that is not selected can be checked without selecting
        // it: nothing changed if its numbers did not.
        let selected_here = conn.selected.as_ref().is_some_and(|s| s.name == *name);
        if let Some(old) = old
            && !selected_here
        {
            let now = conn.status(name)?;
            self.note_count(name, now.exists);
            if now.uid_validity != old.uid_validity {
                return Err(expired(self));
            }
            let quiet = now.uid_next == old.uid_next
                && now.exists == old.exists
                && now.highest_modseq == old.highest_modseq
                && now.highest_modseq != 0;
            if quiet {
                self.pending_removals(folders, folder, old.uid_validity, committed, found);
                return Ok(old.clone());
            }
        }

        let known = old.map(|o| (o.uid_validity, o.highest_modseq));
        let (selected, untagged) = conn.select(name, known)?;
        self.note_count(name, selected.exists);
        if old.is_some_and(|o| o.uid_validity != selected.uid_validity) {
            return Err(expired(self));
        }
        let ctx = Ctx {
            folders,
            folder,
            uid_validity: selected.uid_validity,
        };
        let is_new = old.is_none();
        let start = old.cloned().unwrap_or(MailboxPosition {
            mailbox: name.clone(),
            uid_validity: selected.uid_validity,
            highest_modseq: 0,
            uid_next: 1,
            exists: 0,
        });

        // 1. Messages that arrived.
        let mut arrived = 0u32;
        if selected.uid_next > start.uid_next && selected.exists > 0 {
            // `n:*` always matches the last message, even below n.
            let rows = self.light_rows(conn, ctx, &format!("{}:*", start.uid_next), "")?;
            for row in rows {
                if row.uid >= start.uid_next {
                    arrived += 1;
                    found.added.push(row);
                }
            }
        }
        if is_new {
            self.index
                .lock()
                .set_authoritative(name, selected.uid_validity);
        }

        // 2. Messages that are gone.
        let authoritative = self
            .index
            .lock()
            .get(name)
            .is_some_and(|m| m.authoritative && m.uid_validity == selected.uid_validity);
        let used_qresync = conn.qresync && !is_new && start.highest_modseq > 0;
        let mut vanished: Vec<u32> = Vec::new();
        if used_qresync {
            let mut ranges: Vec<(u32, u32)> = Vec::new();
            for u in &untagged {
                if let Untagged::Vanished { uids, .. } = u {
                    ranges.extend_from_slice(uids);
                }
            }
            ranges.retain(|(first, _)| *first < start.uid_next);
            if !ranges.is_empty() {
                if !authoritative {
                    // Messages are gone and nothing here says which.
                    return Err(expired(self));
                }
                let index = self.index.lock();
                if let Some(mailbox) = index.get(name) {
                    vanished = mailbox
                        .live()
                        .map(|(uid, _)| uid)
                        .filter(|uid| ranges_contain(&ranges, *uid))
                        .collect();
                }
            }
        } else if !is_new && selected.exists != start.exists.saturating_add(arrived) {
            if !authoritative {
                return Err(expired(self));
            }
            if start.uid_next > 1 {
                let present = Self::search_all(conn, start.uid_next - 1)?;
                let index = self.index.lock();
                if let Some(mailbox) = index.get(name) {
                    vanished = mailbox
                        .live()
                        .map(|(uid, _)| uid)
                        .filter(|uid| *uid < start.uid_next && !ranges_contain(&present, *uid))
                        .collect();
                }
            }
        }
        if !authoritative && !is_new {
            // No record of this mailbox (no state directory, or it was
            // lost) and nothing is missing: describe what is there now, so
            // that later removals can be named.
            if start.uid_next > 1 && selected.exists > 0 {
                self.light_rows(conn, ctx, &format!("1:{}", start.uid_next - 1), "")?;
            }
            self.index
                .lock()
                .set_authoritative(name, selected.uid_validity);
        }
        if !vanished.is_empty() {
            let mut index = self.index.lock();
            let generation =
                *new_generation.get_or_insert_with(|| index.next_generation(committed));
            for uid in vanished {
                index.mark_gone(name, uid, generation);
            }
        }
        self.pending_removals(folders, folder, selected.uid_validity, committed, found);

        // 3. Flags and labels of messages we already knew.
        if !is_new && start.uid_next > 1 && selected.exists > 0 {
            let old_range = format!("1:{}", start.uid_next - 1);
            if selected.highest_modseq > 0 && start.highest_modseq > 0 {
                if selected.highest_modseq > start.highest_modseq {
                    let rows = self.light_rows(
                        conn,
                        ctx,
                        &old_range,
                        &format!("(CHANGEDSINCE {})", start.highest_modseq),
                    )?;
                    found
                        .replaced
                        .extend(rows.into_iter().filter(|r| r.uid < start.uid_next));
                }
            } else {
                // No mod-sequences: compare the newest part of the mailbox
                // with what was last reported.
                let before: Vec<(u32, u32)> = {
                    let index = self.index.lock();
                    index
                        .get(name)
                        .map(|m| {
                            let mut live: Vec<(u32, u32)> = m
                                .live()
                                .filter(|(uid, _)| *uid < start.uid_next)
                                .map(|(uid, entry)| (uid, entry.sig))
                                .collect();
                            let skip = live.len().saturating_sub(self.tuning.flag_window);
                            live.split_off(skip)
                        })
                        .unwrap_or_default()
                };
                let uids: Vec<u32> = before.iter().map(|(uid, _)| *uid).collect();
                for set in seqsets(&uids, 100) {
                    for row in self.light_rows(conn, ctx, &set, "")? {
                        let was = before
                            .iter()
                            .find(|(uid, _)| *uid == row.uid)
                            .map(|(_, sig)| *sig);
                        if was.is_some_and(|sig| sig != row.entry.sig) {
                            found.replaced.push(row);
                        }
                    }
                }
            }
        }

        Ok(MailboxPosition {
            mailbox: name.clone(),
            uid_validity: selected.uid_validity,
            highest_modseq: selected.highest_modseq,
            uid_next: selected.uid_next,
            exists: selected.exists,
        })
    }

    /// The UIDs `1..=upto` that exist in the selected mailbox, as ranges.
    fn search_all(conn: &mut Conn, upto: u32) -> Op<Vec<(u32, u32)>> {
        let cmd = if conn.has("ESEARCH") {
            // RFC 4731: the answer comes back as a compact sequence set.
            Cmd::new("UID SEARCH RETURN (ALL)").raw(&format!("UID 1:{upto}"))
        } else {
            Cmd::new("UID SEARCH").raw(&format!("UID 1:{upto}"))
        };
        let response = conn.run(cmd)?;
        let mut ranges = Vec::new();
        for u in &response.untagged {
            match u {
                Untagged::Esearch { all: Some(all), .. } => ranges.extend_from_slice(all),
                Untagged::Search(uids) => ranges.extend(uids.iter().map(|uid| (*uid, *uid))),
                _ => {}
            }
        }
        Ok(ranges)
    }

    // ----- listing -----------------------------------------------------------

    fn gmail_plan(folders: &Folders, request: &ListThreadsRequest) -> Plan {
        let has = |id: &str| request.label_ids.iter().any(|l| l.as_str() == id);
        let name = |role: Role| folders.by_role(role).map(|f| f.name.clone());
        let mailboxes: Vec<String> = if has(sys::TRASH) {
            name(Role::Trash).into_iter().collect()
        } else if has(sys::SPAM) {
            name(Role::Junk).into_iter().collect()
        } else {
            let mut list: Vec<String> = name(Role::All).into_iter().collect();
            if request.include_spam_trash {
                list.extend(name(Role::Trash));
                list.extend(name(Role::Junk));
            }
            list
        };
        let mut keys = Vec::new();
        fn pair(keys: &mut Vec<Key>, name: &str, value: String) {
            keys.push(Key::Raw(name.to_owned()));
            keys.push(Key::Text(value));
        }
        for id in &request.label_ids {
            let label = |keys: &mut Vec<Key>, token: &str| {
                pair(keys, "X-GM-LABELS", token.to_owned());
            };
            match id.as_str() {
                sys::TRASH | sys::SPAM => {}
                sys::INBOX => label(&mut keys, "\\Inbox"),
                sys::SENT => label(&mut keys, "\\Sent"),
                sys::DRAFT => label(&mut keys, "\\Draft"),
                sys::IMPORTANT => label(&mut keys, "\\Important"),
                sys::STARRED => label(&mut keys, "\\Starred"),
                sys::UNREAD => keys.push(Key::Raw("UNSEEN".into())),
                other => match other.strip_prefix("CATEGORY_") {
                    Some(category) => pair(
                        &mut keys,
                        "X-GM-RAW",
                        format!("category:{}", category.to_ascii_lowercase()),
                    ),
                    None => label(&mut keys, &utf7_encode(other)),
                },
            }
        }
        if let Some(query) = request.query.as_deref().filter(|q| !q.trim().is_empty()) {
            keys.push(Key::Raw("X-GM-RAW".into()));
            keys.push(Key::Text(query.trim().to_owned()));
        }
        Plan { mailboxes, keys }
    }

    fn plain_plan(folders: &Folders, request: &ListThreadsRequest) -> Plan {
        let mut keys = Vec::new();
        let mut folder: Option<Option<String>> = None;
        for id in &request.label_ids {
            match id.as_str() {
                sys::UNREAD => keys.push(Key::Raw("UNSEEN".into())),
                sys::STARRED => keys.push(Key::Raw("FLAGGED".into())),
                other => {
                    // A message is in one folder: two folder labels at once
                    // match nothing.
                    let found = folders.folder_for_label(other).map(|f| f.name.clone());
                    folder = Some(match folder {
                        None => found,
                        Some(previous) if previous == found => found,
                        Some(_) => None,
                    });
                }
            }
        }
        let mailboxes: Vec<String> = match folder {
            Some(Some(name)) => vec![name],
            Some(None) => Vec::new(),
            None => folders
                .sync_set()
                .into_iter()
                .filter(|f| {
                    request.include_spam_trash || !matches!(f.role, Role::Trash | Role::Junk)
                })
                .map(|f| f.name.clone())
                .collect(),
        };
        if let Some(query) = request.query.as_deref() {
            keys.extend(translate_query(query));
        }
        Plan { mailboxes, keys }
    }

    fn search_command(keys: &[Key]) -> Cmd {
        let mut body = Cmd::new("");
        for key in keys {
            body = match key {
                Key::Raw(text) => body.raw(text),
                Key::Text(text) => body.string(text),
            };
        }
        // CHARSET has to come first and is only needed for non-ASCII
        // strings (which the encoder sends as literals).
        let mut cmd = Cmd::new(if body.non_ascii {
            "UID SEARCH CHARSET UTF-8"
        } else {
            "UID SEARCH"
        });
        cmd.non_ascii = body.non_ascii;
        // `body` starts with an empty text part followed by " key …".
        for part in body.parts {
            match (cmd.parts.last_mut(), part) {
                (Some(crate::proto::CmdPart::Text(last)), crate::proto::CmdPart::Text(text)) => {
                    last.push_str(&text);
                }
                (_, part) => cmd.parts.push(part),
            }
        }
        cmd
    }

    pub(crate) fn list_thread_ids_impl(
        &self,
        request: &ListThreadsRequest,
    ) -> Result<ThreadIdPage> {
        let max = request.max_results.clamp(1, 500) as usize;
        self.with_conn(None, |conn| {
            let folders = self.folder_list(conn, false)?;
            let plan = if folders.gmail {
                Self::gmail_plan(&folders, request)
            } else {
                Self::plain_plan(&folders, request)
            };
            // The token is "<upper uid bound>|<mailbox>".
            let (mut phase, mut bound) = match request.page_token.as_deref() {
                None => (0, None),
                Some(token) => {
                    let (bound, mailbox) = token
                        .split_once('|')
                        .ok_or_else(|| Error::Invalid("unknown page token".into()))?;
                    let bound: u32 = bound
                        .parse()
                        .map_err(|_| Error::Invalid("unknown page token".into()))?;
                    match plan.mailboxes.iter().position(|m| m == mailbox) {
                        Some(phase) => (phase, Some(bound)),
                        // The folder is gone: nothing left to list.
                        None => (plan.mailboxes.len(), None),
                    }
                }
            };
            let first_page = request.page_token.is_none();
            let mut thread_ids: Vec<ThreadId> = Vec::new();
            let mut seen: HashSet<ThreadId> = HashSet::new();
            let mut estimate = 0u64;
            while phase < plan.mailboxes.len() {
                let Some(folder) = folders.by_name(&plan.mailboxes[phase]) else {
                    phase += 1;
                    bound = None;
                    continue;
                };
                let rest = self.list_in(
                    conn,
                    &folders,
                    folder,
                    &plan.mailboxes[..phase],
                    &plan.keys,
                    bound,
                    first_page,
                    max,
                    &mut thread_ids,
                    &mut seen,
                    &mut estimate,
                )?;
                match rest {
                    // The page is full and this mailbox has more.
                    Some(next) if next > 0 => {
                        bound = Some(next);
                        break;
                    }
                    _ => {
                        phase += 1;
                        bound = None;
                        if thread_ids.len() >= max {
                            break;
                        }
                    }
                }
            }
            self.index.lock().flush();
            let next_page_token = plan
                .mailboxes
                .get(phase)
                .filter(|_| !thread_ids.is_empty())
                .map(|mailbox| match bound {
                    Some(bound) => format!("{bound}|{mailbox}"),
                    None => format!("{}|{mailbox}", u32::MAX),
                });
            Ok(ThreadIdPage {
                thread_ids,
                next_page_token,
                result_size_estimate: estimate,
            })
        })
    }

    /// Threads among `rows` that an earlier page of the same listing has
    /// already returned: through a newer message in this mailbox (above
    /// the page's `bound`) or a message in a mailbox listed before it.
    #[allow(clippy::too_many_arguments)]
    fn listed_before(
        &self,
        conn: &mut Conn,
        ctx: Ctx<'_>,
        keys: &[Key],
        bound: Option<u32>,
        earlier: &[String],
        matching: Option<&[u32]>,
        rows: &[Row],
    ) -> Op<HashSet<u64>> {
        let mut out: HashSet<u64> = HashSet::new();
        let name = &ctx.folder.name;
        let mut thrids: Vec<u64> = rows.iter().map(|r| r.entry.thrid).collect();
        thrids.sort_unstable();
        thrids.dedup();
        if keys.is_empty() && !earlier.is_empty() {
            let index = self.index.lock();
            for thrid in &thrids {
                if index
                    .thread_members(*thrid)
                    .iter()
                    .any(|(mailbox, _)| earlier.contains(mailbox))
                {
                    out.insert(*thrid);
                }
            }
        }
        let Some(bound) = bound else {
            return Ok(out);
        };
        if ctx.folders.gmail {
            // Ask the server: which of these conversations have a
            // (matching) message above the bound?
            let mut newer: Vec<u32> = Vec::new();
            for chunk in thrids.chunks(25) {
                let mut all = vec![Key::Raw(format!("UID {}:*", bound.saturating_add(1)))];
                all.extend_from_slice(keys);
                let mut chain = String::new();
                for (i, thrid) in chunk.iter().enumerate() {
                    if i + 1 < chunk.len() {
                        chain.push_str("OR ");
                    }
                    chain.push_str(&format!("X-GM-THRID {thrid} "));
                }
                all.push(Key::Raw(chain.trim_end().to_owned()));
                let uids = conn.run(Self::search_command(&all))?.search_uids();
                // `n:*` also matches the last message when n is beyond it.
                newer.extend(uids.into_iter().filter(|uid| *uid > bound));
            }
            for set in seqsets(&newer, 100) {
                for row in self.light_rows(conn, ctx, &set, "")? {
                    if row.uid > bound {
                        out.insert(row.entry.thrid);
                    }
                }
            }
        } else {
            // Plain servers: the index knows every message (see
            // `current_cursor`); for a search, the matching UIDs are cached.
            let mut unknown: Vec<u32> = Vec::new();
            {
                let index = self.index.lock();
                let mailbox = index.get(name);
                match matching {
                    None => {
                        for thrid in &thrids {
                            if index
                                .thread_members(*thrid)
                                .iter()
                                .any(|(m, uid)| m == name && *uid > bound)
                            {
                                out.insert(*thrid);
                            }
                        }
                    }
                    Some(uids) => {
                        for uid in uids.iter().filter(|uid| **uid > bound) {
                            match mailbox.and_then(|m| m.entries.get(uid)) {
                                Some(entry) if entry.gone == 0 => {
                                    out.insert(entry.thrid);
                                }
                                _ => unknown.push(*uid),
                            }
                        }
                    }
                }
            }
            for set in seqsets(&unknown, 100) {
                for row in self.light_rows(conn, ctx, &set, "")? {
                    out.insert(row.entry.thrid);
                }
            }
        }
        Ok(out)
    }

    /// Add thread ids of `folder` (newest first, UIDs at or below `bound`)
    /// to the page until it holds `max`. Returns the bound to continue
    /// from, or `None`/0 when the mailbox is exhausted.
    #[allow(clippy::too_many_arguments)]
    fn list_in(
        &self,
        conn: &mut Conn,
        folders: &Folders,
        folder: &Folder,
        earlier: &[String],
        keys: &[Key],
        bound: Option<u32>,
        first_page: bool,
        max: usize,
        thread_ids: &mut Vec<ThreadId>,
        seen: &mut HashSet<ThreadId>,
        estimate: &mut u64,
    ) -> Op<Option<u32>> {
        // A first visit selects afresh to see the newest mail.
        let selected = if bound.is_none() {
            conn.select(&folder.name, None)?.0
        } else {
            conn.ensure_selected(&folder.name)?
        };
        self.note_count(&folder.name, selected.exists);
        let ctx = Ctx {
            folders,
            folder,
            uid_validity: selected.uid_validity,
        };
        let top = selected.uid_next.saturating_sub(1);
        let mut high = bound.map_or(top, |b| b.min(top));
        if selected.exists == 0 || high == 0 {
            return Ok(None);
        }
        // Only a continued listing can have listed something before.
        let token_bound = bound.filter(|b| *b < top);

        if keys.is_empty() {
            *estimate += u64::from(selected.exists);
            // Walk down the UID range in windows; UIDs have gaps, so the
            // window widens while it comes back thin.
            let mut window = (max as u32).saturating_mul(2).max(64);
            loop {
                let low = high.saturating_sub(window - 1).max(1);
                let mut rows: Vec<Row> = self
                    .light_rows(conn, ctx, &format!("{low}:{high}"), "")?
                    .into_iter()
                    .filter(|r| r.uid >= low && r.uid <= high)
                    .collect();
                let thin = (rows.len() as u32) < window / 4;
                rows.sort_by_key(|row| std::cmp::Reverse(row.uid));
                rows.retain(|r| !seen.contains(&r.thread_id));
                let skip =
                    self.listed_before(conn, ctx, keys, token_bound, earlier, None, &rows)?;
                for row in rows {
                    if skip.contains(&row.entry.thrid) {
                        continue;
                    }
                    if seen.insert(row.thread_id.clone()) {
                        thread_ids.push(row.thread_id);
                        if thread_ids.len() >= max {
                            return Ok(Some(row.uid - 1));
                        }
                    }
                }
                if low == 1 {
                    return Ok(None);
                }
                high = low - 1;
                if thin {
                    window = window.saturating_mul(2).min(1 << 16);
                }
            }
        }

        let command = Self::search_command(keys);
        let cache_key = format!("{}\u{0}{:?}", folder.name, command.parts);
        let cached = (!first_page)
            .then(|| {
                self.search_cache
                    .lock()
                    .as_ref()
                    .filter(|(key, _)| *key == cache_key)
                    .map(|(_, uids)| uids.clone())
            })
            .flatten();
        let uids = match cached {
            Some(uids) => uids,
            None => {
                let mut uids = conn.run(command)?.search_uids();
                uids.sort_unstable_by(|a, b| b.cmp(a));
                uids.dedup();
                let uids = Arc::new(uids);
                *self.search_cache.lock() = Some((cache_key, uids.clone()));
                uids
            }
        };
        *estimate += uids.len() as u64;
        let candidates: Vec<u32> = uids.iter().copied().filter(|uid| *uid <= high).collect();
        for chunk in candidates.chunks(max.saturating_mul(2).max(32)) {
            let mut rows = Vec::new();
            for set in seqsets(chunk, 100) {
                rows.extend(self.light_rows(conn, ctx, &set, "")?);
            }
            rows.retain(|r| chunk.contains(&r.uid) && !seen.contains(&r.thread_id));
            rows.sort_by_key(|row| std::cmp::Reverse(row.uid));
            let skip = self.listed_before(
                conn,
                ctx,
                keys,
                token_bound,
                earlier,
                Some(uids.as_slice()),
                &rows,
            )?;
            for row in rows {
                if skip.contains(&row.entry.thrid) {
                    continue;
                }
                if seen.insert(row.thread_id.clone()) {
                    thread_ids.push(row.thread_id);
                    if thread_ids.len() >= max {
                        let next = row.uid - 1;
                        // More matches below?
                        return Ok(candidates.iter().any(|uid| *uid <= next).then_some(next));
                    }
                }
            }
        }
        Ok(None)
    }
}

/// Translate Gmail-style search text for a server without `X-GM-RAW`:
/// `rfc822msgid:`, `from:`, `to:`, `cc:`, `subject:`, `before:`, `after:`,
/// `is:unread|read|starred`; everything else is searched as text.
fn translate_query(query: &str) -> Vec<Key> {
    let mut keys = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for c in query.chars() {
        match c {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    for word in words {
        let (operator, value) = match word.split_once(':') {
            Some((op, value)) if !value.is_empty() => (op.to_ascii_lowercase(), value.to_owned()),
            _ => (String::new(), word.clone()),
        };
        let mut pair = |name: &str, value: &str| {
            keys.push(Key::Raw(name.to_owned()));
            keys.push(Key::Text(value.to_owned()));
        };
        match operator.as_str() {
            "rfc822msgid" => pair("HEADER Message-ID", &value),
            "from" => pair("FROM", &value),
            "to" => pair("TO", &value),
            "cc" => pair("CC", &value),
            "subject" => pair("SUBJECT", &value),
            "before" | "after" => match crate::proto::parse_query_date(&value) {
                Some(secs) => keys.push(Key::Raw(format!(
                    "{} {}",
                    if operator == "before" {
                        "BEFORE"
                    } else {
                        "SINCE"
                    },
                    crate::proto::format_search_date(secs)
                ))),
                None => pair("TEXT", &word),
            },
            "is" => match value.to_ascii_lowercase().as_str() {
                "unread" => keys.push(Key::Raw("UNSEEN".into())),
                "read" => keys.push(Key::Raw("SEEN".into())),
                "starred" => keys.push(Key::Raw("FLAGGED".into())),
                _ => {}
            },
            _ => pair("TEXT", &word),
        }
    }
    if keys.is_empty() {
        keys.push(Key::Raw("ALL".into()));
    }
    keys
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::CmdPart;

    #[test]
    fn gmail_queries_are_translated_for_plain_servers() {
        let keys = translate_query(
            "rfc822msgid:<a@b> from:ada subject:\"q3 plan\" after:2026/01/02 is:unread café",
        );
        assert_eq!(
            keys,
            vec![
                Key::Raw("HEADER Message-ID".into()),
                Key::Text("<a@b>".into()),
                Key::Raw("FROM".into()),
                Key::Text("ada".into()),
                Key::Raw("SUBJECT".into()),
                Key::Text("q3 plan".into()),
                Key::Raw("SINCE 2-Jan-2026".into()),
                Key::Raw("UNSEEN".into()),
                Key::Raw("TEXT".into()),
                Key::Text("café".into()),
            ]
        );
        assert_eq!(translate_query("  "), vec![Key::Raw("ALL".into())]);
    }

    #[test]
    fn search_commands_declare_the_charset_only_when_needed() {
        let ascii = ImapBackend::search_command(&[
            Key::Raw("X-GM-RAW".into()),
            Key::Text("in:inbox \"x\"".into()),
        ]);
        assert_eq!(
            ascii.parts,
            vec![CmdPart::Text(
                "UID SEARCH X-GM-RAW \"in:inbox \\\"x\\\"\"".into()
            )]
        );
        let utf8 = ImapBackend::search_command(&[
            Key::Raw("X-GM-RAW".into()),
            Key::Text("café".into()),
            Key::Raw("UNSEEN".into()),
        ]);
        assert_eq!(
            utf8.parts,
            vec![
                CmdPart::Text("UID SEARCH CHARSET UTF-8 X-GM-RAW ".into()),
                CmdPart::Literal("café".as_bytes().to_vec()),
                CmdPart::Text(" UNSEEN".into()),
            ]
        );
    }
}
