//! [`ImapBackend`]: [`MailBackend`] over IMAP + SMTP for one account.
//!
//! Two personalities share the code below. On a server with `X-GM-EXT-1`
//! (Gmail) the backend works from the `\All` mailbox, so every message is
//! fetched once, and speaks Gmail's ids and labels. On any other server
//! folders stand in for labels, message ids are derived from folder,
//! UIDVALIDITY and UID, and threads are formed from `References`.
//!
//! This file holds construction, the connection pool plumbing, fetching and
//! every mutation; `sync.rs` holds the cursor, incremental sync and
//! listing, `idle.rs` the push connection.

use crate::conn::{Conn, ImapError, Secret, StageFail};
use crate::folders::{Folder, Folders, Role, hash64};
use crate::index::{Entry, UidIndex, label_sig};
use crate::mime::{self, HeaderFields};
use crate::net::{Fail, IoOptions, tls_config};
use crate::pool::{Pool, Slot};
use crate::proto::{Cmd, FetchItems, Untagged, seqsets, utf7_encode};
use crate::provider::TrustRoots;
use crate::smtp::Smtp;
use parking_lot::Mutex;
use rumomail_core::account::{
    AccessTokenSource, AppPassword, AuthMethod, Capabilities, ConnectionErrorKind, ServerProfile,
    ServerSettings, SyncCursor,
};
use rumomail_core::backend::{
    ChangePage, HistoryPage, LabelSpec, ListThreadsRequest, MailBackend, MessageFormat, Profile,
    PushSignal, RemoteDraftRef, RemoteLabel, RemoteMessage, RemoteThread, SentMessage,
    ThreadIdPage,
};
use rumomail_core::ids::{
    AccountId, AttachmentId, DraftId, HistoryId, LabelId, MessageId, ThreadId,
};
use rumomail_core::model::{LabelKind, Message, MessageBody, system_labels as sys};
use rumomail_core::mutation::LabelDelta;
use rumomail_core::time::Timestamp;
use rumomail_core::{CancelToken, Error, Result};
use rustls::ClientConfig;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// Timing and placement knobs. The defaults are what the app uses; tests
/// shorten the intervals.
#[derive(Clone, Debug)]
pub struct Tuning {
    pub connect_timeout: Duration,
    /// Longest silence tolerated while waiting for the server.
    pub io_timeout: Duration,
    /// `IDLE` is ended and issued again after this long (servers drop an
    /// idle connection after 30 minutes; RFC 2177 says 29 at most).
    pub idle_refresh: Duration,
    /// A pooled connection unused for this long is probed with `NOOP`
    /// before use and reopened if the server has closed it.
    pub probe_after: Duration,
    /// How often and how long apart the sent copy is looked for after SMTP
    /// accepted a message.
    pub sent_lookup_attempts: u32,
    pub sent_lookup_pause: Duration,
    /// On servers without CONDSTORE: how many of the newest messages have
    /// their flags compared on each sync.
    pub flag_window: usize,
    /// Where the UID index is persisted (`imap-index-<account>.bin`).
    /// `None`: in memory, rebuilt from the server once per session.
    pub state_dir: Option<PathBuf>,
}

impl Default for Tuning {
    fn default() -> Self {
        Tuning {
            connect_timeout: Duration::from_secs(15),
            io_timeout: Duration::from_secs(60),
            idle_refresh: Duration::from_secs(25 * 60),
            probe_after: Duration::from_secs(30),
            sent_lookup_attempts: 4,
            sent_lookup_pause: Duration::from_millis(400),
            flag_window: 500,
            state_dir: None,
        }
    }
}

/// An error inside a pooled operation: the server's refusal / a transport
/// failure, or an already-classified contract error.
pub(crate) enum OpError {
    Imap(ImapError),
    Core(Error),
}

impl From<ImapError> for OpError {
    fn from(e: ImapError) -> Self {
        OpError::Imap(e)
    }
}
impl From<Fail> for OpError {
    fn from(e: Fail) -> Self {
        OpError::Imap(ImapError::Fail(e))
    }
}
impl From<Error> for OpError {
    fn from(e: Error) -> Self {
        OpError::Core(e)
    }
}

pub(crate) type Op<T> = std::result::Result<T, OpError>;

/// A message row of a light fetch: ids and labels, nothing else.
#[derive(Clone, Debug)]
pub(crate) struct Row {
    pub uid: u32,
    pub message_id: MessageId,
    pub thread_id: ThreadId,
    pub labels: Vec<LabelId>,
    pub entry: Entry,
}

/// A mailbox as an operation sees it.
#[derive(Clone, Copy)]
pub(crate) struct Ctx<'a> {
    pub folders: &'a Folders,
    pub folder: &'a Folder,
    pub uid_validity: u32,
}

/// See the module docs. One per account, shared by the sync worker, the
/// push thread and on-demand fetches (`Send + Sync`; connections come from
/// an internal pool).
pub struct ImapBackend {
    pub(crate) account_id: AccountId,
    email: String,
    pub(crate) settings: ServerSettings,
    // Held for the lifetime of the backend so reconnecting needs no Keychain
    // prompt. `AppPassword` redacts itself in `Debug` and is zeroed on drop.
    password: Option<AppPassword>,
    oauth: Option<Arc<dyn AccessTokenSource>>,
    roots: TrustRoots,
    pub(crate) tuning: Tuning,
    tls: OnceLock<std::result::Result<Arc<ClientConfig>, Fail>>,
    pub(crate) pool: Pool,
    /// The connection dedicated to IDLE.
    pub(crate) idle: Mutex<Option<Conn>>,
    /// Wakes the IDLE wait while one is running (`close`).
    pub(crate) idle_waker: Mutex<Option<crate::net::Waker>>,
    pub(crate) folders: Mutex<Option<Arc<Folders>>>,
    /// The server's capabilities, once a connection has been opened.
    caps: Mutex<Option<HashSet<String>>>,
    pub(crate) index: Mutex<UidIndex>,
    /// Message counts last seen per mailbox (to skip empty Trash/Spam).
    pub(crate) counts: Mutex<HashMap<String, u32>>,
    /// The UIDs of the last search, for its following pages.
    pub(crate) search_cache: Mutex<Option<(String, Arc<Vec<u32>>)>>,
}

impl ImapBackend {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        account_id: AccountId,
        email: String,
        settings: ServerSettings,
        password: Option<AppPassword>,
        oauth: Option<Arc<dyn AccessTokenSource>>,
        roots: TrustRoots,
        pool_size: usize,
        tuning: Tuning,
    ) -> Self {
        let index = match &tuning.state_dir {
            Some(dir) => UidIndex::open(&dir.join(format!("imap-index-{account_id}.bin"))),
            None => UidIndex::in_memory(),
        };
        Self {
            account_id,
            email,
            settings,
            password,
            oauth,
            roots,
            tuning,
            tls: OnceLock::new(),
            // One connection of the budget is the IDLE connection.
            pool: Pool::new(pool_size.saturating_sub(1).max(1)),
            idle: Mutex::new(None),
            idle_waker: Mutex::new(None),
            folders: Mutex::new(None),
            caps: Mutex::new(None),
            index: Mutex::new(index),
            counts: Mutex::new(HashMap::new()),
            search_cache: Mutex::new(None),
        }
    }

    pub fn email(&self) -> &str {
        &self.email
    }

    pub fn settings(&self) -> &ServerSettings {
        &self.settings
    }

    /// What the server announced, once connected.
    pub fn server_profile(&self) -> Option<ServerProfile> {
        let caps = self.caps.lock();
        let caps = caps.as_ref()?;
        Some(profile_of(caps, 0))
    }

    /// Connections currently open in the pool (not counting IDLE).
    pub fn pooled_connections(&self) -> usize {
        self.pool.live()
    }

    // ----- connections -------------------------------------------------------

    pub(crate) fn error(&self, e: OpError) -> Error {
        match e {
            OpError::Core(e) => e,
            OpError::Imap(e) => e.into_error(self.settings.provider, self.account_id),
        }
    }

    fn secret(&self) -> std::result::Result<Secret, Error> {
        match self.settings.auth {
            AuthMethod::Password => match &self.password {
                Some(password) => Ok(Secret::Password(password.clone())),
                None => Err(Error::AuthRequired {
                    account_id: Some(self.account_id),
                    message: "The app password for this account is missing. Enter it again.".into(),
                }),
            },
            AuthMethod::XOAuth2 => {
                let source = self.oauth.as_ref().ok_or_else(|| {
                    Error::Config("Sign in with Google is not set up for this account.".into())
                })?;
                Ok(Secret::Bearer(source.access_token(&self.email)?))
            }
        }
    }

    fn tls(&self) -> std::result::Result<Arc<ClientConfig>, Fail> {
        self.tls.get_or_init(|| tls_config(&self.roots)).clone()
    }

    pub(crate) fn io_options(&self, cancel: Option<&CancelToken>) -> IoOptions {
        IoOptions {
            connect_timeout: self.tuning.connect_timeout,
            io_timeout: self.tuning.io_timeout,
            cancel: cancel.cloned(),
        }
    }

    /// Open and sign in a new connection.
    pub(crate) fn open_conn(&self, cancel: Option<&CancelToken>) -> Result<Conn> {
        let secret = self.secret()?;
        let tls = self
            .tls()
            .map_err(|f| f.into_error(self.settings.provider, self.account_id))?;
        let mut conn = Conn::open(
            &self.settings.imap,
            &self.settings.username,
            &secret,
            &tls,
            &self.io_options(cancel),
            &mut |_| {},
        )
        .map_err(|StageFail { fail, .. }| {
            fail.into_error(self.settings.provider, self.account_id)
        })?;
        conn.set_cancel(None);
        *self.caps.lock() = Some(conn.caps.clone());
        Ok(conn)
    }

    /// Run `op` on a pooled connection. A transport failure drops the
    /// connection; a refusal keeps it.
    pub(crate) fn with_conn<T>(
        &self,
        prefer: Option<&str>,
        op: impl FnOnce(&mut Conn) -> Op<T>,
    ) -> Result<T> {
        let (slot, epoch) = self.pool.acquire(prefer);
        let mut conn = match slot {
            Slot::Reuse(mut conn) => {
                // A connection the server closed while it sat idle is
                // replaced without the caller noticing.
                let stale = conn.last_used.elapsed() >= self.tuning.probe_after
                    && conn.run(Cmd::new("NOOP")).is_err();
                if stale {
                    conn.shutdown();
                    None
                } else {
                    Some(conn)
                }
            }
            Slot::Open => None,
        };
        if conn.is_none() {
            match self.open_conn(None) {
                Ok(opened) => conn = Some(opened),
                Err(e) => {
                    self.pool.release(None, epoch);
                    return Err(e);
                }
            }
        }
        let Some(mut conn) = conn else {
            self.pool.release(None, epoch);
            return Err(Error::Internal("no IMAP connection".into()));
        };
        let result = op(&mut conn);
        let broken = match &result {
            Err(OpError::Imap(e)) => e.is_fatal(),
            Err(OpError::Core(e)) => matches!(e, Error::Network(_) | Error::Cancelled),
            Ok(_) => false,
        };
        if broken {
            conn.shutdown();
            self.pool.release(None, epoch);
        } else {
            self.pool.release(Some(conn), epoch);
        }
        result.map_err(|e| self.error(e))
    }

    pub(crate) fn is_gmail(conn: &Conn) -> bool {
        conn.has("X-GM-EXT-1")
    }

    /// The server's folders (cached; `refresh` re-reads them).
    pub(crate) fn folder_list(&self, conn: &mut Conn, refresh: bool) -> Op<Arc<Folders>> {
        if !refresh && let Some(folders) = self.folders.lock().clone() {
            return Ok(folders);
        }
        let response = conn.run(Cmd::new("LIST").string("").string("*"))?;
        let folders = Arc::new(Folders::from_list(&response.untagged, Self::is_gmail(conn)));
        *self.folders.lock() = Some(folders.clone());
        Ok(folders)
    }

    /// On Gmail, All Mail: messages and threads are looked up there first,
    /// and a pooled connection that has it selected saves a SELECT (slow on
    /// a large mailbox). `None` before the folders are known.
    fn all_mail_hint(&self) -> Option<String> {
        let folders = self.folders.lock();
        let folders = folders.as_ref()?;
        if !folders.gmail {
            return None;
        }
        folders.by_role(Role::All).map(|f| f.name.clone())
    }

    pub(crate) fn note_count(&self, mailbox: &str, exists: u32) {
        self.counts.lock().insert(mailbox.to_owned(), exists);
    }

    /// Select `folder` (if it is not selected already) and describe it.
    pub(crate) fn enter<'a>(
        &self,
        conn: &mut Conn,
        folders: &'a Folders,
        folder: &'a Folder,
    ) -> Op<Ctx<'a>> {
        let selected = conn.ensure_selected(&folder.name)?;
        self.note_count(&folder.name, selected.exists);
        Ok(Ctx {
            folders,
            folder,
            uid_validity: selected.uid_validity,
        })
    }

    // ----- ids and labels ----------------------------------------------------

    pub(crate) fn hex(id: u64) -> String {
        format!("{id:x}")
    }

    fn parse_hex(id: &str) -> Option<u64> {
        u64::from_str_radix(id, 16).ok()
    }

    /// The contract's label ids for a message.
    fn labels(ctx: Ctx<'_>, items: &FetchItems) -> Vec<LabelId> {
        let mut out: Vec<LabelId> = Vec::new();
        let mut push = |id: &str| {
            if !out.iter().any(|l| l.as_str() == id) {
                out.push(LabelId::new(id));
            }
        };
        if ctx.folders.gmail {
            for label in items.gm_labels.as_deref().unwrap_or(&[]) {
                match label.to_ascii_lowercase().as_str() {
                    "\\inbox" => push(sys::INBOX),
                    "\\sent" => push(sys::SENT),
                    "\\important" => push(sys::IMPORTANT),
                    "\\draft" | "\\drafts" => push(sys::DRAFT),
                    "\\starred" | "\\flagged" => push(sys::STARRED),
                    "\\trash" => push(sys::TRASH),
                    "\\spam" | "\\junk" => push(sys::SPAM),
                    // Other backslash names are Gmail-internal.
                    other if other.starts_with('\\') => {}
                    _ => push(label),
                }
            }
            match ctx.folder.role {
                Role::Trash => push(sys::TRASH),
                Role::Junk => push(sys::SPAM),
                _ => {}
            }
        } else {
            push(ctx.folders.label_of(ctx.folder).as_str());
        }
        if items.has_flag("\\Draft") {
            push(sys::DRAFT);
        }
        if items.has_flag("\\Flagged") {
            push(sys::STARRED);
        }
        if !items.has_flag("\\Seen") {
            push(sys::UNREAD);
        }
        out
    }

    /// Ids, labels and index entry of a fetched message. `None` when the
    /// response lacks what identifies it (an unsolicited flag update).
    fn row(&self, ctx: Ctx<'_>, items: &FetchItems) -> Option<Row> {
        let uid = items.uid?;
        items.flags.as_ref()?;
        let labels = Self::labels(ctx, items);
        let sig = label_sig(&labels);
        let (message_id, thread_id, entry) = if ctx.folders.gmail {
            let msgid = items.gm_msgid?;
            let thrid = items.gm_thrid?;
            (
                MessageId::new(Self::hex(msgid)),
                ThreadId::new(Self::hex(thrid)),
                Entry {
                    msgid,
                    thrid,
                    sig,
                    gone: 0,
                },
            )
        } else {
            let headers = items.section_starting("HEADER.FIELDS")?;
            let message_id = Self::plain_message_id(ctx.folder, ctx.uid_validity, uid);
            let fields = mime::parse_headers(headers);
            let thrid = hash64(fields.thread_root().unwrap_or(message_id.as_str()));
            (
                message_id,
                ThreadId::new(format!("{thrid:016x}")),
                Entry {
                    msgid: 0,
                    thrid,
                    sig,
                    gone: 0,
                },
            )
        };
        Some(Row {
            uid,
            message_id,
            thread_id,
            labels,
            entry,
        })
    }

    pub(crate) fn plain_message_id(folder: &Folder, uid_validity: u32, uid: u32) -> MessageId {
        MessageId::new(format!("{}:{}:{}", folder.id, uid_validity, uid))
    }

    /// `(folder id, uidvalidity, uid)` of a message id of a plain server.
    fn parse_plain_id(id: &str) -> Option<(&str, u32, u32)> {
        let mut parts = id.split(':');
        let folder = parts.next()?;
        let uid_validity = parts.next()?.parse().ok()?;
        let uid = parts.next()?.parse().ok()?;
        parts
            .next()
            .is_none()
            .then_some((folder, uid_validity, uid))
    }

    /// The ids of an index entry, as the engine knows them.
    pub(crate) fn entry_ids(
        folders: &Folders,
        folder: &Folder,
        uid_validity: u32,
        uid: u32,
        entry: &Entry,
    ) -> (MessageId, ThreadId) {
        if folders.gmail {
            (
                MessageId::new(Self::hex(entry.msgid)),
                ThreadId::new(Self::hex(entry.thrid)),
            )
        } else {
            (
                Self::plain_message_id(folder, uid_validity, uid),
                ThreadId::new(format!("{:016x}", entry.thrid)),
            )
        }
    }

    fn light_items(gmail: bool) -> String {
        if gmail {
            "(UID FLAGS X-GM-MSGID X-GM-THRID X-GM-LABELS)".to_owned()
        } else {
            format!(
                "(UID FLAGS BODY.PEEK[HEADER.FIELDS ({})])",
                mime::THREAD_FIELDS
            )
        }
    }

    fn meta_items(gmail: bool) -> String {
        let gm = if gmail {
            " X-GM-MSGID X-GM-THRID X-GM-LABELS"
        } else {
            ""
        };
        format!(
            "(UID FLAGS INTERNALDATE RFC822.SIZE{gm} BODYSTRUCTURE BODY.PEEK[HEADER.FIELDS ({})])",
            mime::HEADER_FIELDS
        )
    }

    /// Ids and labels of the messages in `set` (a sequence-set of UIDs),
    /// recorded in the index. `modifier` is appended to the command
    /// (`(CHANGEDSINCE n)`).
    pub(crate) fn light_rows(
        &self,
        conn: &mut Conn,
        ctx: Ctx<'_>,
        set: &str,
        modifier: &str,
    ) -> Op<Vec<Row>> {
        let mut cmd = Cmd::new("UID FETCH")
            .raw(set)
            .raw(&Self::light_items(ctx.folders.gmail));
        if !modifier.is_empty() {
            cmd = cmd.raw(modifier);
        }
        let response = conn.run(cmd)?;
        let rows: Vec<Row> = response
            .fetches()
            .filter_map(|items| self.row(ctx, items))
            .collect();
        let mut index = self.index.lock();
        for row in &rows {
            index.put(&ctx.folder.name, ctx.uid_validity, row.uid, row.entry);
        }
        Ok(rows)
    }

    // ----- fetching messages -------------------------------------------------

    /// Fetch the messages with `uids` from the selected mailbox of `ctx`.
    pub(crate) fn fetch_messages(
        &self,
        conn: &mut Conn,
        ctx: Ctx<'_>,
        uids: &[u32],
        format: MessageFormat,
    ) -> Op<Vec<RemoteMessage>> {
        struct Pending {
            uid: u32,
            message: Message,
            structure: Option<crate::proto::BodyPart>,
            row: Row,
        }
        let gmail = ctx.folders.gmail;
        let mut pending: Vec<Pending> = Vec::new();
        for set in seqsets(uids, 100) {
            let response = conn.run(
                Cmd::new("UID FETCH")
                    .raw(&set)
                    .raw(&Self::meta_items(gmail)),
            )?;
            for items in response.fetches() {
                let Some(row) = self.row(ctx, items) else {
                    continue;
                };
                let Some(headers) = items.section_starting("HEADER.FIELDS") else {
                    continue;
                };
                let fields: HeaderFields = mime::parse_headers(headers);
                let date = items
                    .internal_date
                    .map(Timestamp::from_secs)
                    .or(fields.date)
                    .unwrap_or(Timestamp(0));
                let attachments = items
                    .body_structure
                    .as_ref()
                    .map(mime::attachments)
                    .unwrap_or_default();
                pending.push(Pending {
                    uid: row.uid,
                    message: Message {
                        account_id: self.account_id,
                        id: row.message_id.clone(),
                        thread_id: row.thread_id.clone(),
                        from: fields.from,
                        to: fields.to,
                        cc: fields.cc,
                        bcc: fields.bcc,
                        reply_to: fields.reply_to,
                        subject: fields.subject,
                        snippet: String::new(),
                        date,
                        label_ids: row.labels.clone(),
                        size_estimate: items.size.unwrap_or(0),
                        rfc822_message_id: fields.message_id,
                        in_reply_to: fields.in_reply_to,
                        references: fields.references,
                        attachments,
                        history_id: None,
                        unsubscribe: fields.unsubscribe,
                        delivered_to: fields.delivered_to,
                    },
                    structure: items.body_structure.clone(),
                    row,
                });
            }
        }

        // Which sections each message needs: the whole text for `Full`,
        // the start of one text part for the snippet otherwise.
        let full = format == MessageFormat::Full;
        let mut groups: HashMap<String, Vec<u32>> = HashMap::new();
        let mut wanted: HashMap<u32, (Vec<String>, Vec<String>)> = HashMap::new();
        for p in &pending {
            let Some(structure) = &p.structure else {
                continue;
            };
            let layout = mime::layout(structure);
            let sections = |parts: &[&crate::proto::BodyPart]| -> Vec<String> {
                parts.iter().map(|part| part.section.clone()).collect()
            };
            let (plain, html) = if full {
                (sections(&layout.plain), sections(&layout.html))
            } else if let Some(first) = layout.plain.first() {
                (vec![first.section.clone()], Vec::new())
            } else if let Some(first) = layout.html.first() {
                (Vec::new(), vec![first.section.clone()])
            } else {
                (Vec::new(), Vec::new())
            };
            if plain.is_empty() && html.is_empty() {
                continue;
            }
            let key = plain
                .iter()
                .chain(&html)
                .map(|s| {
                    if full {
                        format!("BODY.PEEK[{s}]")
                    } else {
                        format!("BODY.PEEK[{s}]<0.{}>", mime::SNIPPET_BYTES)
                    }
                })
                .collect::<Vec<_>>()
                .join(" ");
            groups.entry(key).or_default().push(p.uid);
            wanted.insert(p.uid, (plain, html));
        }
        let mut texts: HashMap<u32, FetchItems> = HashMap::new();
        let mut keys: Vec<&String> = groups.keys().collect();
        keys.sort();
        for key in keys {
            for set in seqsets(&groups[key], 100) {
                let response =
                    conn.run(Cmd::new("UID FETCH").raw(&set).raw(&format!("(UID {key})")))?;
                for items in response.fetches() {
                    if let Some(uid) = items.uid
                        && !items.sections.is_empty()
                    {
                        texts.insert(uid, items.clone());
                    }
                }
            }
        }

        let mut out = Vec::with_capacity(pending.len());
        {
            let mut index = self.index.lock();
            for p in &pending {
                index.put(&ctx.folder.name, ctx.uid_validity, p.uid, p.row.entry);
            }
        }
        for mut p in pending {
            let mut body = MessageBody::default();
            if let (Some(structure), Some((plain, html)), Some(items)) =
                (&p.structure, wanted.get(&p.uid), texts.get(&p.uid))
            {
                let decode = |section: &String| -> Option<String> {
                    let part = structure.find(section)?;
                    let data = items.section(section)?;
                    Some(mime::decode_text(
                        data,
                        &part.encoding,
                        part.param("charset"),
                        !full,
                    ))
                };
                let plain: Vec<String> = plain.iter().filter_map(decode).collect();
                let html: Vec<String> = html.iter().filter_map(decode).collect();
                if !plain.is_empty() {
                    body.plain = Some(plain.join("\n"));
                }
                if !html.is_empty() {
                    body.html = Some(html.join("\n"));
                }
            }
            p.message.snippet = match (&body.plain, &body.html) {
                (Some(plain), _) if !plain.trim().is_empty() => mime::snippet_from_plain(plain),
                (_, Some(html)) => mime::snippet_from_html(html),
                _ => String::new(),
            };
            out.push(RemoteMessage {
                message: p.message,
                body: full.then_some(body),
                // BODYSTRUCTURE lists the attachments in either format.
                attachments_known: p.structure.is_some(),
            });
        }
        Ok(out)
    }

    /// `UID SEARCH` with an OR-chain of `key <number>` terms, in chunks.
    fn search_numbers(conn: &mut Conn, key: &str, numbers: &[u64]) -> Op<Vec<u32>> {
        let mut out = Vec::new();
        for chunk in numbers.chunks(25) {
            let mut text = String::new();
            for (i, n) in chunk.iter().enumerate() {
                if i + 1 < chunk.len() {
                    text.push_str("OR ");
                }
                text.push_str(&format!("{key} {n} "));
            }
            let response = conn.run(Cmd::new("UID SEARCH").raw(text.trim_end()))?;
            out.extend(response.search_uids());
        }
        out.sort_unstable();
        out.dedup();
        Ok(out)
    }

    /// The Gmail mailboxes a message can be in, All Mail first. Trash and
    /// Spam are left out while they are known to be empty.
    fn gmail_places<'a>(&self, folders: &'a Folders, include_empty: bool) -> Vec<&'a Folder> {
        let counts = self.counts.lock();
        folders
            .sync_set()
            .into_iter()
            .filter(|f| {
                f.role == Role::All || include_empty || counts.get(&f.name).copied() != Some(0)
            })
            .collect()
    }

    /// Fetch every message matching `key` (`X-GM-THRID` / `X-GM-MSGID`)
    /// from All Mail, Trash and Spam.
    fn gmail_fetch_by(
        &self,
        conn: &mut Conn,
        folders: &Folders,
        key: &str,
        numbers: &[u64],
        format: MessageFormat,
    ) -> Op<Vec<RemoteMessage>> {
        let mut out = Vec::new();
        if numbers.is_empty() {
            return Ok(out);
        }
        // A message id names one message: once every one is found (nearly
        // always in All Mail, searched first) Trash and Spam need no
        // SELECT and SEARCH round trips. Thread ids span folders.
        let by_message = key == "X-GM-MSGID";
        for folder in self.gmail_places(folders, false) {
            if by_message && out.len() >= numbers.len() {
                break;
            }
            let ctx = self.enter(conn, folders, folder)?;
            let uids = Self::search_numbers(conn, key, numbers)?;
            if !uids.is_empty() {
                out.extend(self.fetch_messages(conn, ctx, &uids, format)?);
            }
        }
        Ok(out)
    }

    /// Make the index of every synced folder complete (plain servers find
    /// a thread's messages through it).
    pub(crate) fn ensure_index(&self, conn: &mut Conn, folders: &Folders) -> Op<()> {
        for folder in folders.sync_set() {
            let ctx = self.enter(conn, folders, folder)?;
            let complete = self
                .index
                .lock()
                .get(&folder.name)
                .is_some_and(|m| m.authoritative && m.uid_validity == ctx.uid_validity);
            if complete {
                continue;
            }
            let exists = conn.selected.as_ref().map_or(0, |s| s.exists);
            if exists > 0 {
                self.light_rows(conn, ctx, "1:*", "")?;
            }
            self.index
                .lock()
                .set_authoritative(&folder.name, ctx.uid_validity);
        }
        self.index.lock().flush();
        Ok(())
    }

    /// Where the messages of plain-server threads are: folder -> UIDs.
    fn plain_members(
        &self,
        conn: &mut Conn,
        folders: &Folders,
        threads: &[ThreadId],
    ) -> Op<Vec<(String, Vec<u32>)>> {
        self.ensure_index(conn, folders)?;
        let index = self.index.lock();
        let mut by_folder: HashMap<String, Vec<u32>> = HashMap::new();
        for id in threads {
            let Some(thrid) = Self::parse_hex(id.as_str()) else {
                continue;
            };
            for (mailbox, uid) in index.thread_members(thrid) {
                by_folder.entry(mailbox).or_default().push(uid);
            }
        }
        let mut out: Vec<(String, Vec<u32>)> = by_folder.into_iter().collect();
        out.sort();
        Ok(out)
    }

    /// Where the plain-server messages with these ids are: folder -> UIDs.
    /// Ids of another UIDVALIDITY no longer exist and are skipped.
    fn plain_locate(
        &self,
        conn: &mut Conn,
        folders: &Folders,
        ids: &[MessageId],
    ) -> Op<Vec<(String, Vec<u32>)>> {
        self.plain_locate_checked(conn, folders, ids, false)
    }

    /// [`Self::plain_locate`] for a change: an id of another UIDVALIDITY is
    /// `Error::StaleTarget` instead of being skipped, so the outbox remaps
    /// it by `Message-ID` (or shows the failure) rather than reporting a
    /// change that touched nothing.
    fn plain_locate_for_change(
        &self,
        conn: &mut Conn,
        folders: &Folders,
        ids: &[MessageId],
    ) -> Op<Vec<(String, Vec<u32>)>> {
        self.plain_locate_checked(conn, folders, ids, true)
    }

    fn plain_locate_checked(
        &self,
        conn: &mut Conn,
        folders: &Folders,
        ids: &[MessageId],
        stale_is_error: bool,
    ) -> Op<Vec<(String, Vec<u32>)>> {
        let mut by_folder: HashMap<String, Vec<(u32, u32)>> = HashMap::new();
        for id in ids {
            if let Some((fid, uid_validity, uid)) = Self::parse_plain_id(id.as_str())
                && let Some(folder) = folders.by_id(fid)
            {
                by_folder
                    .entry(folder.name.clone())
                    .or_default()
                    .push((uid_validity, uid));
            }
        }
        let mut out = Vec::new();
        let mut names: Vec<String> = by_folder.keys().cloned().collect();
        names.sort();
        for name in names {
            let Some(folder) = folders.by_name(&name) else {
                continue;
            };
            let ctx = self.enter(conn, folders, folder)?;
            if stale_is_error
                && by_folder[&name]
                    .iter()
                    .any(|(uid_validity, _)| *uid_validity != ctx.uid_validity)
            {
                return Err(OpError::Core(Error::StaleTarget(name)));
            }
            let uids: Vec<u32> = by_folder[&name]
                .iter()
                .filter(|(uid_validity, _)| *uid_validity == ctx.uid_validity)
                .map(|(_, uid)| *uid)
                .collect();
            if !uids.is_empty() {
                out.push((name, uids));
            }
        }
        Ok(out)
    }

    fn fetch_places(
        &self,
        conn: &mut Conn,
        folders: &Folders,
        places: &[(String, Vec<u32>)],
        format: MessageFormat,
    ) -> Op<Vec<RemoteMessage>> {
        let mut out = Vec::new();
        for (name, uids) in places {
            let Some(folder) = folders.by_name(name) else {
                continue;
            };
            let ctx = self.enter(conn, folders, folder)?;
            out.extend(self.fetch_messages(conn, ctx, uids, format)?);
        }
        Ok(out)
    }

    /// Where one message is: (folder name, uid).
    fn locate(
        &self,
        conn: &mut Conn,
        folders: &Folders,
        id: &MessageId,
    ) -> Op<Option<(String, u32)>> {
        if folders.gmail {
            let Some(msgid) = Self::parse_hex(id.as_str()) else {
                return Ok(None);
            };
            for folder in self.gmail_places(folders, true) {
                self.enter(conn, folders, folder)?;
                if let Some(uid) = Self::search_numbers(conn, "X-GM-MSGID", &[msgid])?.first() {
                    return Ok(Some((folder.name.clone(), *uid)));
                }
            }
            Ok(None)
        } else {
            Ok(self
                .plain_locate(conn, folders, std::slice::from_ref(id))?
                .into_iter()
                .next()
                .and_then(|(name, uids)| Some((name, *uids.first()?))))
        }
    }

    // ----- mutations ---------------------------------------------------------

    fn store(conn: &mut Conn, uids: &[u32], operation: &str, what: &str) -> Op<()> {
        for set in seqsets(uids, 100) {
            conn.run(Cmd::new("UID STORE").raw(&set).raw(operation).raw(what))?;
        }
        Ok(())
    }

    /// The destination UIDs of a `COPYUID` response code.
    fn copy_uids(response: &crate::conn::Response) -> Vec<u32> {
        let from_code = |status: &crate::proto::StatusLine| -> Option<Vec<u32>> {
            if status.code_name().as_deref() != Some("COPYUID") {
                return None;
            }
            let destination = status.code_args()?.split(' ').nth(2)?;
            Some(crate::proto::expand_ranges(&crate::proto::parse_seqset(
                destination,
            )))
        };
        from_code(&response.status)
            .or_else(|| {
                response.untagged.iter().find_map(|u| match u {
                    Untagged::Status(status) => from_code(status),
                    _ => None,
                })
            })
            .unwrap_or_default()
    }

    /// Move `uids` of the selected mailbox to `target`; the new UIDs when
    /// the server reports them.
    fn move_uids(&self, conn: &mut Conn, uids: &[u32], target: &str) -> Op<Vec<u32>> {
        let mut moved = Vec::new();
        for set in seqsets(uids, 100) {
            if conn.has("MOVE") {
                let response = conn.run(Cmd::new("UID MOVE").raw(&set).mailbox(target))?;
                moved.extend(Self::copy_uids(&response));
            } else {
                let response = conn.run(Cmd::new("UID COPY").raw(&set).mailbox(target))?;
                moved.extend(Self::copy_uids(&response));
                conn.run(
                    Cmd::new("UID STORE")
                        .raw(&set)
                        .raw("+FLAGS.SILENT")
                        .raw("(\\Deleted)"),
                )?;
                Self::expunge(conn, &set)?;
            }
        }
        // The target's message count is no longer what we remembered.
        self.counts.lock().remove(target);
        Ok(moved)
    }

    fn expunge(conn: &mut Conn, set: &str) -> Op<()> {
        if conn.has("UIDPLUS") {
            conn.run(Cmd::new("UID EXPUNGE").raw(set))?;
        } else {
            // Without UIDPLUS only everything flagged \Deleted can be
            // expunged; nothing else in this mailbox was flagged by us.
            conn.run(Cmd::new("EXPUNGE"))?;
        }
        Ok(())
    }

    /// The `X-GM-LABELS` spelling of a label id; `None` for what cannot be
    /// changed through labels.
    fn gmail_label_token(label: &str) -> Option<String> {
        Some(match label {
            sys::INBOX => "\\Inbox".to_owned(),
            sys::IMPORTANT => "\\Important".to_owned(),
            sys::UNREAD
            | sys::STARRED
            | sys::TRASH
            | sys::SPAM
            | sys::SENT
            | sys::DRAFT
            | sys::CHAT => return None,
            other if other.starts_with("CATEGORY_") || other.starts_with("local:") => return None,
            other => crate::proto::quote(&utf7_encode(other)),
        })
    }

    fn flag_changes(delta: &LabelDelta) -> Vec<(&'static str, &'static str)> {
        let adds = |id: &str| delta.add.iter().any(|l| l.as_str() == id);
        let removes = |id: &str| delta.remove.iter().any(|l| l.as_str() == id);
        let mut out = Vec::new();
        if removes(sys::UNREAD) {
            out.push(("+FLAGS.SILENT", "(\\Seen)"));
        }
        if adds(sys::UNREAD) {
            out.push(("-FLAGS.SILENT", "(\\Seen)"));
        }
        if adds(sys::STARRED) {
            out.push(("+FLAGS.SILENT", "(\\Flagged)"));
        }
        if removes(sys::STARRED) {
            out.push(("-FLAGS.SILENT", "(\\Flagged)"));
        }
        out
    }

    /// Apply `delta` to Gmail messages found with `key` (thread or message
    /// ids).
    fn gmail_modify(
        &self,
        conn: &mut Conn,
        folders: &Folders,
        key: &str,
        numbers: &[u64],
        delta: &LabelDelta,
    ) -> Op<()> {
        if numbers.is_empty() || delta.is_empty() {
            return Ok(());
        }
        let adds = |id: &str| delta.add.iter().any(|l| l.as_str() == id);
        let removes = |id: &str| delta.remove.iter().any(|l| l.as_str() == id);
        let all = folders
            .by_role(Role::All)
            .ok_or_else(|| Error::unsupported("the All Mail folder (it is hidden from IMAP)"))?;

        // Out of Trash / Spam first, so the rest applies to the restored
        // messages too.
        for (label, role) in [(sys::TRASH, Role::Trash), (sys::SPAM, Role::Junk)] {
            if !removes(label) || adds(label) {
                continue;
            }
            let Some(folder) = folders.by_role(role) else {
                continue;
            };
            self.enter(conn, folders, folder)?;
            let uids = Self::search_numbers(conn, key, numbers)?;
            if !uids.is_empty() {
                let target = if adds(sys::INBOX) {
                    folders.inbox()
                } else {
                    all.name.as_str()
                };
                self.move_uids(conn, &uids, target)?;
            }
        }

        self.enter(conn, folders, all)?;
        let uids = Self::search_numbers(conn, key, numbers)?;
        if uids.is_empty() {
            return Ok(());
        }
        for (operation, flags) in Self::flag_changes(delta) {
            Self::store(conn, &uids, operation, flags)?;
        }
        let tokens = |labels: &[LabelId]| -> Vec<String> {
            labels
                .iter()
                .filter_map(|l| Self::gmail_label_token(l.as_str()))
                .collect()
        };
        let add = tokens(&delta.add);
        if !add.is_empty() {
            Self::store(
                conn,
                &uids,
                "+X-GM-LABELS.SILENT",
                &format!("({})", add.join(" ")),
            )?;
        }
        let remove = tokens(&delta.remove);
        if !remove.is_empty() {
            Self::store(
                conn,
                &uids,
                "-X-GM-LABELS.SILENT",
                &format!("({})", remove.join(" ")),
            )?;
        }
        for (label, role) in [(sys::TRASH, Role::Trash), (sys::SPAM, Role::Junk)] {
            if adds(label)
                && let Some(folder) = folders.by_role(role)
            {
                self.move_uids(conn, &uids, &folder.name)?;
                break;
            }
        }
        Ok(())
    }

    /// The archive folder of a plain server, created on first use.
    fn archive_folder(&self, conn: &mut Conn, folders: &Folders) -> Op<String> {
        if let Some(folder) = folders.by_role(Role::Archive) {
            return Ok(folder.name.clone());
        }
        let name = "Archive".to_owned();
        match conn.run(Cmd::new("CREATE").mailbox(&name)) {
            Ok(_) => {}
            Err(e) if e.is_fatal() => return Err(e.into()),
            // It exists already.
            Err(_) => {}
        }
        self.folder_list(conn, true)?;
        Ok(name)
    }

    /// Move everything in `folder` (plain server) to the archive folder, so
    /// that deleting the folder loses no mail. `Error::Invalid` for the
    /// archive folder itself while it holds mail, and when the folder
    /// cannot be emptied.
    fn empty_folder_into_archive(
        &self,
        conn: &mut Conn,
        folders: &Folders,
        folder: &Folder,
    ) -> Op<()> {
        // New mail can be filed into the folder while it is being emptied.
        for _ in 0..3 {
            // A fresh SELECT: a cached selection may predate new arrivals.
            conn.select(&folder.name, None)?;
            let mut uids = conn.run(Cmd::new("UID SEARCH").raw("ALL"))?.search_uids();
            if uids.is_empty() {
                return Ok(());
            }
            if folder.role == Role::Archive {
                return Err(Error::Invalid(
                    "The archive folder still holds mail. Move its messages elsewhere before deleting it."
                        .into(),
                )
                .into());
            }
            uids.sort_unstable();
            let archive = self.archive_folder(conn, folders)?;
            if archive == folder.name {
                return Err(Error::Invalid(
                    "This folder holds mail and there is no other folder to keep it in.".into(),
                )
                .into());
            }
            conn.ensure_selected(&folder.name)?;
            self.move_uids(conn, &uids, &archive)?;
        }
        Err(Error::Invalid(
            "The folder keeps receiving mail and could not be emptied; it was not deleted.".into(),
        )
        .into())
    }

    /// Apply `delta` to messages of a plain server: flags in place, a label
    /// change as a move between folders.
    fn plain_modify(
        &self,
        conn: &mut Conn,
        folders: &Folders,
        places: &[(String, Vec<u32>)],
        delta: &LabelDelta,
    ) -> Op<()> {
        let adds = |id: &str| delta.add.iter().any(|l| l.as_str() == id);
        for (name, uids) in places {
            let Some(folder) = folders.by_name(name) else {
                continue;
            };
            self.enter(conn, folders, folder)?;
            for (operation, flags) in Self::flag_changes(delta) {
                Self::store(conn, uids, operation, flags)?;
            }
            let here = folders.label_of(folder);
            let leaving = delta.remove.contains(&here);
            // Where the messages of this folder should go, if anywhere.
            let explicit = if adds(sys::TRASH) {
                folders.by_role(Role::Trash).map(|f| f.name.clone())
            } else if adds(sys::SPAM) {
                folders.by_role(Role::Junk).map(|f| f.name.clone())
            } else {
                delta
                    .add
                    .iter()
                    .filter(|l| {
                        !matches!(
                            l.as_str(),
                            sys::UNREAD | sys::STARRED | sys::IMPORTANT | sys::SENT | sys::DRAFT
                        )
                    })
                    .find_map(|l| folders.folder_for_label(l.as_str()))
                    .map(|f| f.name.clone())
            };
            // Sent mail and drafts stay where they are unless trashed.
            let pinned = matches!(folder.role, Role::Sent | Role::Drafts)
                && !adds(sys::TRASH)
                && !adds(sys::SPAM);
            let target = match explicit {
                Some(target) => Some(target),
                None if leaving && matches!(folder.role, Role::Trash | Role::Junk) => {
                    Some(folders.inbox().to_owned())
                }
                None if leaving && !pinned => Some(self.archive_folder(conn, folders)?),
                None => None,
            };
            if let Some(target) = target
                && target != *name
                && !pinned
            {
                self.move_uids(conn, uids, &target)?;
            }
        }
        Ok(())
    }

    fn modify(
        &self,
        threads: Option<&[ThreadId]>,
        messages: &[MessageId],
        delta: &LabelDelta,
    ) -> Result<()> {
        self.with_conn(None, |conn| {
            let folders = self.folder_list(conn, false)?;
            if folders.gmail {
                let (key, numbers): (&str, Vec<u64>) = match threads {
                    Some(ids) => (
                        "X-GM-THRID",
                        ids.iter()
                            .filter_map(|i| Self::parse_hex(i.as_str()))
                            .collect(),
                    ),
                    None => (
                        "X-GM-MSGID",
                        messages
                            .iter()
                            .filter_map(|i| Self::parse_hex(i.as_str()))
                            .collect(),
                    ),
                };
                self.gmail_modify(conn, &folders, key, &numbers, delta)
            } else {
                // A label that has no folder yet gets one, as Gmail creates
                // a label on first use.
                let mut folders = folders;
                for label in &delta.add {
                    let id = label.as_str();
                    let system = matches!(
                        id,
                        sys::INBOX
                            | sys::SENT
                            | sys::DRAFT
                            | sys::TRASH
                            | sys::SPAM
                            | sys::UNREAD
                            | sys::STARRED
                            | sys::IMPORTANT
                            | sys::CHAT
                    ) || id.starts_with("CATEGORY_")
                        || id.starts_with("local:")
                        || id.trim().is_empty();
                    if system || folders.folder_for_label(id).is_some() {
                        continue;
                    }
                    match conn.run(Cmd::new("CREATE").mailbox(&folders.server_name(id))) {
                        Ok(_) => {}
                        Err(e) if e.is_fatal() => return Err(e.into()),
                        // Someone else created it meanwhile.
                        Err(_) => {}
                    }
                    folders = self.folder_list(conn, true)?;
                }
                let places = match threads {
                    Some(ids) => self.plain_members(conn, &folders, ids)?,
                    None => self.plain_locate_for_change(conn, &folders, messages)?,
                };
                self.plain_modify(conn, &folders, &places, delta)
            }
        })
    }

    // ----- drafts and sending ------------------------------------------------

    /// `APPEND` a message; the ids of the stored copy.
    fn append(
        &self,
        conn: &mut Conn,
        folders: &Folders,
        folder: &Folder,
        flags: &str,
        rfc822: &[u8],
    ) -> Op<Option<Row>> {
        let response = conn.run(
            Cmd::new("APPEND")
                .mailbox(&folder.name)
                .raw(flags)
                .literal(rfc822.to_vec()),
        )?;
        self.counts.lock().remove(&folder.name);
        let appended: Option<u32> = (response.status.code_name().as_deref() == Some("APPENDUID"))
            .then(|| response.status.code_args()?.split(' ').nth(1)?.parse().ok())
            .flatten();
        // Selecting afresh makes the new message visible to this session.
        let (selected, _) = conn.select(&folder.name, None)?;
        let ctx = Ctx {
            folders,
            folder,
            uid_validity: selected.uid_validity,
        };
        let uid = match appended {
            Some(uid) => Some(uid),
            None => {
                // No UIDPLUS: find it by its Message-ID.
                let fields = mime::parse_headers(rfc822);
                match fields.message_id {
                    Some(id) => conn
                        .run(Cmd::new("UID SEARCH").raw("HEADER Message-ID").string(&id))?
                        .search_uids()
                        .into_iter()
                        .max(),
                    None => selected.uid_next.checked_sub(1).filter(|u| *u > 0),
                }
            }
        };
        let Some(uid) = uid else {
            return Ok(None);
        };
        let rows = self.light_rows(conn, ctx, &uid.to_string(), "")?;
        Ok(rows.into_iter().find(|r| r.uid == uid))
    }

    fn drafts_folder<'a>(&self, folders: &'a Folders) -> Op<&'a Folder> {
        folders
            .by_role(Role::Drafts)
            .ok_or_else(|| OpError::Core(Error::unsupported("saving drafts on the server")))
    }

    /// Remove the draft `id` from the server for good.
    fn remove_draft(&self, conn: &mut Conn, folders: &Folders, id: &DraftId) -> Op<()> {
        let drafts = self.drafts_folder(folders)?;
        let ctx = self.enter(conn, folders, drafts)?;
        let uids: Vec<u32> = if folders.gmail {
            match Self::parse_hex(id.as_str()) {
                Some(msgid) => Self::search_numbers(conn, "X-GM-MSGID", &[msgid])?,
                None => Vec::new(),
            }
        } else {
            match Self::parse_plain_id(id.as_str()) {
                Some((fid, uid_validity, uid))
                    if fid == drafts.id && uid_validity == ctx.uid_validity =>
                {
                    vec![uid]
                }
                _ => Vec::new(),
            }
        };
        if uids.is_empty() {
            return Ok(());
        }
        let trash = folders.by_role(Role::Trash);
        match trash {
            // Gmail only deletes for good from the Trash: move there, then
            // expunge there. Expunging from Drafts would merely archive
            // or trash the draft depending on the account's settings.
            Some(trash) if folders.gmail => {
                let moved = self.move_uids(conn, &uids, &trash.name)?;
                conn.select(&trash.name, None)?;
                let targets = if moved.is_empty() {
                    match Self::parse_hex(id.as_str()) {
                        Some(msgid) => Self::search_numbers(conn, "X-GM-MSGID", &[msgid])?,
                        None => Vec::new(),
                    }
                } else {
                    moved
                };
                for set in seqsets(&targets, 100) {
                    conn.run(
                        Cmd::new("UID STORE")
                            .raw(&set)
                            .raw("+FLAGS.SILENT")
                            .raw("(\\Deleted)"),
                    )?;
                    Self::expunge(conn, &set)?;
                }
            }
            _ => {
                for set in seqsets(&uids, 100) {
                    conn.run(
                        Cmd::new("UID STORE")
                            .raw(&set)
                            .raw("+FLAGS.SILENT")
                            .raw("(\\Deleted)"),
                    )?;
                    Self::expunge(conn, &set)?;
                }
            }
        }
        Ok(())
    }

    /// Delete every draft in Drafts that carries the `Message-ID` of
    /// `rfc822` except `kept`.
    fn remove_other_copies(
        &self,
        conn: &mut Conn,
        folders: &Folders,
        kept: &Row,
        rfc822: &[u8],
    ) -> Op<()> {
        let Some(message_id) = mime::parse_headers(rfc822).message_id else {
            return Ok(());
        };
        let drafts = self.drafts_folder(folders)?;
        let ctx = self.enter(conn, folders, drafts)?;
        let search = if folders.gmail {
            Cmd::new("UID SEARCH")
                .raw("X-GM-RAW")
                .string(&format!("rfc822msgid:{message_id}"))
        } else {
            Cmd::new("UID SEARCH")
                .raw("HEADER Message-ID")
                .string(&message_id)
        };
        let mut others: Vec<u32> = conn
            .run(search)?
            .search_uids()
            .into_iter()
            .filter(|uid| *uid != kept.uid)
            .collect();
        others.sort_unstable();
        let mut stale = Vec::new();
        for set in seqsets(&others, 100) {
            stale.extend(self.light_rows(conn, ctx, &set, "")?);
        }
        for row in stale {
            if row.message_id != kept.message_id {
                self.remove_draft(conn, folders, &DraftId::new(row.message_id.as_str()))?;
            }
        }
        Ok(())
    }

    fn save_draft(&self, replaces: Option<&DraftId>, rfc822: &[u8]) -> Result<RemoteDraftRef> {
        self.with_conn(None, |conn| {
            let folders = self.folder_list(conn, false)?;
            let drafts = self.drafts_folder(&folders)?;
            let row = self
                .append(conn, &folders, drafts, "(\\Draft \\Seen)", rfc822)?
                .ok_or_else(|| {
                    Error::Internal("the server stored the draft but it cannot be found".into())
                })?;
            // An earlier upload whose answer was lost (the connection
            // dropped after the server had stored it) left a copy nobody
            // has an id for. Uploads of one draft share their `Message-ID`,
            // so every other draft carrying it is such a copy, or the
            // version being replaced: only the one just stored stays.
            self.remove_other_copies(conn, &folders, &row, rfc822)?;
            if let Some(old) = replaces
                && old.as_str() != row.message_id.as_str()
            {
                self.remove_draft(conn, &folders, old)?;
            }
            self.index.lock().flush();
            Ok(RemoteDraftRef {
                id: DraftId::new(row.message_id.as_str()),
                message_id: row.message_id,
                thread_id: row.thread_id,
            })
        })
    }

    /// Gmail files the sent copy itself; find it to report its ids. The
    /// copy can take a moment to appear, hence the few attempts.
    fn gmail_sent_copy(
        &self,
        conn: &mut Conn,
        folders: &Folders,
        message_id: &str,
    ) -> Op<Option<Row>> {
        let Some(all) = folders.by_role(Role::All) else {
            return Ok(None);
        };
        for attempt in 0..self.tuning.sent_lookup_attempts {
            if attempt > 0 {
                std::thread::sleep(self.tuning.sent_lookup_pause);
            }
            let (selected, _) = conn.select(&all.name, None)?;
            let ctx = Ctx {
                folders,
                folder: all,
                uid_validity: selected.uid_validity,
            };
            let response = conn.run(
                Cmd::new("UID SEARCH")
                    .raw("X-GM-RAW")
                    .string(&format!("rfc822msgid:{message_id}")),
            )?;
            let mut uids = response.search_uids();
            uids.sort_unstable();
            for set in seqsets(&uids, 100) {
                let rows = self.light_rows(conn, ctx, &set, "")?;
                let sent = rows
                    .into_iter()
                    .filter(|r| !r.labels.iter().any(|l| l.as_str() == sys::DRAFT))
                    .max_by_key(|r| r.uid);
                if sent.is_some() {
                    return Ok(sent);
                }
            }
        }
        Ok(None)
    }

    fn label(id: &str, name: &str, kind: LabelKind) -> RemoteLabel {
        RemoteLabel {
            id: LabelId::new(id),
            name: name.to_owned(),
            kind,
            color: None,
            show_in_sidebar: true,
        }
    }
}

/// What a capability set means for the product.
pub(crate) fn profile_of(caps: &HashSet<String>, messages_total: u64) -> ServerProfile {
    let has = |c: &str| caps.contains(c);
    ServerProfile {
        gmail_extensions: has("X-GM-EXT-1"),
        condstore: has("CONDSTORE") || has("QRESYNC"),
        qresync: has("QRESYNC"),
        idle: has("IDLE"),
        special_use: has("SPECIAL-USE") || has("XLIST"),
        uidplus: has("UIDPLUS"),
        move_ext: has("MOVE"),
        messages_total,
    }
}

impl std::fmt::Debug for ImapBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the password, never a token.
        f.debug_struct("ImapBackend")
            .field("account_id", &self.account_id)
            .field("email", &self.email)
            .field("imap", &self.settings.imap)
            .field("smtp", &self.settings.smtp)
            .finish_non_exhaustive()
    }
}

impl MailBackend for ImapBackend {
    fn account_id(&self) -> AccountId {
        self.account_id
    }

    fn capabilities(&self) -> Capabilities {
        let mut capabilities = Capabilities::imap(self.settings.provider);
        if let Some(caps) = self.caps.lock().as_ref() {
            // What the server actually announced wins over the guess from
            // the provider name.
            let gmail = caps.contains("X-GM-EXT-1");
            capabilities.push = caps.contains("IDLE");
            capabilities.gmail_search = gmail;
            capabilities.multiple_labels = gmail;
        }
        capabilities
    }

    fn current_cursor(&self) -> Result<SyncCursor> {
        self.current_cursor_impl()
    }

    fn changes_since(&self, cursor: &SyncCursor, _page_token: Option<&str>) -> Result<ChangePage> {
        self.changes_since_impl(cursor)
    }

    fn wait_for_push(&self, timeout: Duration, cancel: &CancelToken) -> Result<PushSignal> {
        self.wait_for_push_impl(timeout, cancel)
    }

    fn close(&self) {
        self.pool.close();
        // The push thread notices the new epoch and lets go of its
        // connection (woken now, not at its next timeout); if it is not
        // waiting, drop the connection here.
        if let Some(waker) = self.idle_waker.lock().as_ref() {
            waker.wake();
        }
        if let Some(mut slot) = self.idle.try_lock()
            && let Some(mut conn) = slot.take()
        {
            conn.shutdown();
        }
        self.index.lock().flush();
    }

    fn find_renumbered(
        &self,
        stale: &MessageId,
        rfc822_message_id: &str,
    ) -> Result<Option<MessageId>> {
        // Gmail ids are `X-GM-MSGID`s, which never go stale.
        let Some((fid, _, _)) = Self::parse_plain_id(stale.as_str()) else {
            return Ok(None);
        };
        let wanted = rfc822_message_id.trim();
        if wanted.is_empty() || wanted.contains(['\r', '\n']) {
            return Ok(None);
        }
        self.with_conn(None, |conn| {
            let folders = self.folder_list(conn, false)?;
            let Some(folder) = folders.by_id(fid) else {
                return Ok(None);
            };
            let ctx = self.enter(conn, &folders, folder)?;
            let response = conn.run(
                Cmd::new("UID SEARCH")
                    .raw("HEADER Message-ID")
                    .string(wanted),
            )?;
            let mut uids = response.search_uids();
            uids.sort_unstable();
            // Several copies in one folder: the newest is the one the
            // engine will list after the resync.
            Ok(uids
                .last()
                .map(|uid| Self::plain_message_id(folder, ctx.uid_validity, *uid)))
        })
    }

    fn profile(&self) -> Result<Profile> {
        self.with_conn(None, |conn| {
            let folders = self.folder_list(conn, false)?;
            let main = folders
                .by_role(Role::All)
                .filter(|_| folders.gmail)
                .map_or(folders.inbox().to_owned(), |f| f.name.clone());
            let total = match &conn.selected {
                Some(selected) if selected.name == main => {
                    conn.run(Cmd::new("NOOP"))?;
                    conn.selected.as_ref().map_or(0, |s| s.exists)
                }
                _ => conn.status(&main)?.exists,
            };
            self.note_count(&main, total);
            Ok(Profile {
                email: self.email.clone(),
                history_id: HistoryId(0),
                messages_total: u64::from(total),
                // IMAP does not count conversations; the message count is
                // the upper bound the progress display needs.
                threads_total: u64::from(total),
            })
        })
    }

    fn list_labels(&self) -> Result<Vec<RemoteLabel>> {
        self.with_conn(None, |conn| {
            let folders = self.folder_list(conn, true)?;
            let mut out = Vec::new();
            let system: Vec<&str> = if folders.gmail {
                vec![
                    sys::INBOX,
                    sys::SENT,
                    sys::DRAFT,
                    sys::TRASH,
                    sys::SPAM,
                    sys::STARRED,
                    sys::UNREAD,
                    sys::IMPORTANT,
                ]
            } else {
                let mut ids = vec![sys::INBOX];
                for (role, id) in [
                    (Role::Sent, sys::SENT),
                    (Role::Drafts, sys::DRAFT),
                    (Role::Trash, sys::TRASH),
                    (Role::Junk, sys::SPAM),
                ] {
                    if folders.by_role(role).is_some() {
                        ids.push(id);
                    }
                }
                ids.extend([sys::STARRED, sys::UNREAD]);
                ids
            };
            for id in system {
                out.push(Self::label(id, id, LabelKind::System));
            }
            for folder in &folders.list {
                let user = if folders.gmail {
                    folders.is_user_label(folder)
                } else {
                    folder.selectable && matches!(folder.role, Role::Other | Role::Archive)
                };
                if user {
                    let name = folders.display_name(&folder.name);
                    out.push(Self::label(&name, &name, LabelKind::User));
                }
            }
            Ok(out)
        })
    }

    fn create_label(&self, spec: &LabelSpec) -> Result<RemoteLabel> {
        let name = spec.name.trim().to_owned();
        if name.is_empty() {
            return Err(Error::Invalid("A label needs a name.".into()));
        }
        self.with_conn(None, |conn| {
            let folders = self.folder_list(conn, false)?;
            match conn.run(Cmd::new("CREATE").mailbox(&folders.server_name(&name))) {
                Ok(_) => {}
                Err(ImapError::No(line))
                    if line.code_name().as_deref() == Some("ALREADYEXISTS")
                        || line.text.to_ascii_lowercase().contains("exist")
                        || line.text.to_ascii_lowercase().contains("duplicate") =>
                {
                    // Created by an earlier, interrupted attempt.
                }
                Err(e) => return Err(e.into()),
            }
            self.folder_list(conn, true)?;
            Ok(Self::label(&name, &name, LabelKind::User))
        })
    }

    fn update_label(&self, id: &LabelId, spec: &LabelSpec) -> Result<RemoteLabel> {
        let name = spec.name.trim().to_owned();
        self.with_conn(None, |conn| {
            let folders = self.folder_list(conn, true)?;
            if name != id.as_str() && !name.is_empty() {
                if folders.by_name(&folders.server_name(id.as_str())).is_none() {
                    return Err(Error::not_found(format!("label {id}")).into());
                }
                conn.run(
                    Cmd::new("RENAME")
                        .mailbox(&folders.server_name(id.as_str()))
                        .mailbox(&folders.server_name(&name)),
                )?;
                self.folder_list(conn, true)?;
            }
            // Colours cannot be stored over IMAP (see `Capabilities`).
            let name = if name.is_empty() { id.as_str() } else { &name };
            Ok(Self::label(name, name, LabelKind::User))
        })
    }

    fn delete_label(&self, id: &LabelId) -> Result<()> {
        self.with_conn(None, |conn| {
            let folders = self.folder_list(conn, true)?;
            let server_name = folders.server_name(id.as_str());
            let Some(folder) = folders.by_name(&server_name) else {
                return Ok(());
            };
            if folder.role != Role::Other && folder.role != Role::Archive {
                return Err(Error::Invalid("System folders cannot be deleted.".into()).into());
            }
            if !folders.gmail {
                // On Gmail `DELETE` only removes the label. Here the folder
                // is the only place its messages are, and `DELETE` destroys
                // them with it: they go to the archive first, which is what
                // "losing the label" means for a folder.
                self.empty_folder_into_archive(conn, &folders, folder)?;
            }
            if conn
                .selected
                .as_ref()
                .is_some_and(|s| s.name == server_name)
            {
                // A selected mailbox cannot be deleted.
                conn.run(Cmd::new("CLOSE"))?;
                conn.selected = None;
            }
            conn.run(Cmd::new("DELETE").mailbox(&server_name))?;
            self.folder_list(conn, true)?;
            Ok(())
        })
    }

    fn list_thread_ids(&self, request: &ListThreadsRequest) -> Result<ThreadIdPage> {
        self.list_thread_ids_impl(request)
    }

    fn get_threads(&self, ids: &[ThreadId], format: MessageFormat) -> Result<Vec<RemoteThread>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let all_mail = self.all_mail_hint();
        let messages = self.with_conn(all_mail.as_deref(), |conn| {
            let folders = self.folder_list(conn, false)?;
            let messages = if folders.gmail {
                let numbers: Vec<u64> = ids
                    .iter()
                    .filter_map(|i| Self::parse_hex(i.as_str()))
                    .collect();
                self.gmail_fetch_by(conn, &folders, "X-GM-THRID", &numbers, format)?
            } else {
                let places = self.plain_members(conn, &folders, ids)?;
                self.fetch_places(conn, &folders, &places, format)?
            };
            self.index.lock().flush();
            Ok(messages)
        })?;
        let mut by_thread: HashMap<ThreadId, Vec<RemoteMessage>> = HashMap::new();
        for message in messages {
            by_thread
                .entry(message.message.thread_id.clone())
                .or_default()
                .push(message);
        }
        let mut out = Vec::new();
        for id in ids {
            if let Some(mut messages) = by_thread.remove(id) {
                messages.sort_by(|a, b| {
                    (a.message.date, &a.message.id).cmp(&(b.message.date, &b.message.id))
                });
                out.push(RemoteThread {
                    id: id.clone(),
                    history_id: None,
                    messages,
                });
            }
        }
        Ok(out)
    }

    fn get_messages(&self, ids: &[MessageId], format: MessageFormat) -> Result<Vec<RemoteMessage>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let all_mail = self.all_mail_hint();
        let messages = self.with_conn(all_mail.as_deref(), |conn| {
            let folders = self.folder_list(conn, false)?;
            let messages = if folders.gmail {
                let numbers: Vec<u64> = ids
                    .iter()
                    .filter_map(|i| Self::parse_hex(i.as_str()))
                    .collect();
                self.gmail_fetch_by(conn, &folders, "X-GM-MSGID", &numbers, format)?
            } else {
                let places = self.plain_locate(conn, &folders, ids)?;
                self.fetch_places(conn, &folders, &places, format)?
            };
            self.index.lock().flush();
            Ok(messages)
        })?;
        let mut by_id: HashMap<MessageId, RemoteMessage> = messages
            .into_iter()
            .map(|m| (m.message.id.clone(), m))
            .collect();
        Ok(ids.iter().filter_map(|id| by_id.remove(id)).collect())
    }

    /// IMAP has no history ids; the engine uses the cursor methods.
    fn history(&self, _start: HistoryId, _page_token: Option<&str>) -> Result<HistoryPage> {
        Err(Error::HistoryExpired)
    }

    fn modify_threads(&self, ids: &[ThreadId], delta: &LabelDelta) -> Result<()> {
        self.modify(Some(ids), &[], delta)
    }

    fn modify_messages(&self, ids: &[MessageId], delta: &LabelDelta) -> Result<()> {
        self.modify(None, ids, delta)
    }

    fn trash_threads(&self, ids: &[ThreadId]) -> Result<()> {
        self.modify(
            Some(ids),
            &[],
            &LabelDelta::new(&[sys::TRASH], &[sys::INBOX]),
        )
    }

    fn untrash_threads(&self, ids: &[ThreadId]) -> Result<()> {
        // As `threads.untrash` and the local model (`Mutation::local_delta`):
        // restored conversations return to the Inbox.
        self.modify(
            Some(ids),
            &[],
            &LabelDelta::new(&[sys::INBOX], &[sys::TRASH]),
        )
    }

    fn send_message(&self, rfc822: &[u8], thread_id: Option<&ThreadId>) -> Result<SentMessage> {
        let outgoing = mime::outgoing(rfc822);
        if outgoing.recipients.is_empty() {
            return Err(Error::Invalid("The message has no recipients.".into()));
        }
        let secret = self.secret()?;
        let provider = self.settings.provider;
        let tls = self
            .tls()
            .map_err(|f| f.into_error(provider, self.account_id))?;
        let mut smtp = Smtp::open(
            &self.settings.smtp,
            &self.settings.username,
            &secret,
            &tls,
            &self.io_options(None),
            &mut |_| {},
        )
        .map_err(|StageFail { fail, .. }| {
            // The outgoing server refusing the sign-in is a credential
            // problem like any other.
            let fail = match fail.kind {
                ConnectionErrorKind::SmtpRejected => {
                    Fail::new(ConnectionErrorKind::WrongPassword, fail.detail)
                }
                _ => fail,
            };
            fail.into_error(provider, self.account_id)
        })?;
        smtp.send(&self.email, &outgoing.recipients, &outgoing.data)
            .map_err(|e| e.into_error(provider, self.account_id))?;
        smtp.quit();

        // From here on the message is sent: nothing below may fail the call
        // (the outbox would send it again).
        let local = || {
            let id = format!("local:{}", uuid::Uuid::new_v4());
            SentMessage {
                thread_id: thread_id
                    .cloned()
                    .unwrap_or_else(|| ThreadId::new(id.clone())),
                id: MessageId::new(id),
                label_ids: vec![LabelId::new(sys::SENT)],
            }
        };
        let stored: Result<Option<Row>> = self.with_conn(None, |conn| {
            let folders = self.folder_list(conn, false)?;
            let row = if folders.gmail {
                // Gmail files the sent copy itself: appending one would
                // show the message twice.
                match outgoing.fields.message_id.as_deref() {
                    Some(id) => self.gmail_sent_copy(conn, &folders, id)?,
                    None => None,
                }
            } else {
                // A plain server does not: append the copy (with its Bcc
                // header, as the sender's record).
                match folders.by_role(Role::Sent) {
                    Some(sent) => self.append(conn, &folders, sent, "(\\Seen)", rfc822)?,
                    None => None,
                }
            };
            self.index.lock().flush();
            Ok(row)
        });
        Ok(match stored {
            Ok(Some(row)) => SentMessage {
                id: row.message_id,
                thread_id: row.thread_id,
                label_ids: row
                    .labels
                    .into_iter()
                    .filter(|l| l.as_str() != sys::UNREAD)
                    .collect(),
            },
            Ok(None) => local(),
            Err(e) => {
                tracing::debug!(error = %e, "sent, but the stored copy could not be looked up");
                local()
            }
        })
    }

    fn create_draft(&self, rfc822: &[u8], _thread_id: Option<&ThreadId>) -> Result<RemoteDraftRef> {
        self.save_draft(None, rfc822)
    }

    fn update_draft(
        &self,
        id: &DraftId,
        rfc822: &[u8],
        _thread_id: Option<&ThreadId>,
    ) -> Result<RemoteDraftRef> {
        self.save_draft(Some(id), rfc822)
    }

    fn delete_draft(&self, id: &DraftId) -> Result<()> {
        self.with_conn(None, |conn| {
            let folders = self.folder_list(conn, false)?;
            self.remove_draft(conn, &folders, id)
        })
    }

    /// IMAP cannot send a stored draft; the engine builds the message and
    /// calls `send_message` (see the trait docs).
    fn send_draft(&self, _id: &DraftId) -> Result<SentMessage> {
        Err(Error::unsupported("sending a stored draft directly"))
    }

    fn get_attachment(&self, message: &MessageId, attachment: &AttachmentId) -> Result<Vec<u8>> {
        let section = attachment.as_str().to_owned();
        let valid = !section.is_empty()
            && section
                .split('.')
                .all(|n| n.parse::<u32>().is_ok_and(|n| n > 0));
        if !valid {
            return Err(Error::not_found(format!("attachment {attachment}")));
        }
        self.with_conn(None, |conn| {
            let folders = self.folder_list(conn, false)?;
            let Some((mailbox, uid)) = self.locate(conn, &folders, message)? else {
                return Err(Error::not_found(format!("message {message}")).into());
            };
            conn.ensure_selected(&mailbox)?;
            let response = conn.run(
                Cmd::new("UID FETCH")
                    .raw(&uid.to_string())
                    .raw(&format!("(UID BODYSTRUCTURE BODY.PEEK[{section}])")),
            )?;
            let found = response.fetches().find_map(|items| {
                let part = items.body_structure.as_ref()?.find(&section)?;
                let data = items.section(&section)?;
                Some(mime::decode_transfer(data, &part.encoding, false))
            });
            found.ok_or_else(|| Error::not_found(format!("attachment {attachment}")).into())
        })
    }
}
