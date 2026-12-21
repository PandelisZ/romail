//! The tools: argument types, validation, and the calls into the service.
//!
//! Every tool is planned before it runs: [`plan`] validates the arguments,
//! resolves accounts/labels/threads/drafts against the store, and returns a
//! [`Plan`] holding the audit summary, the confirmation text (for guarded
//! tools) and a closure that performs the action. The guard
//! ([`crate::guard`]) decides between planning and running whether the call
//! may proceed. Tools never see the HTTP request, the bearer token or a
//! token store.

pub mod catalog;
mod outbox;
mod read;
mod rules;
pub mod schema;
mod write;

use crate::redact::Redactor;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use parking_lot::Mutex;
use rumomail_core::account::{Availability, Feature};
use rumomail_core::ids::{AccountId, DraftId, LabelId, SharedLabelId, ThreadId, ThreadKey};
use rumomail_core::labels::label_names_match;
use rumomail_core::mcp::{ConfirmationDetail, McpConfig, tools as names};
use rumomail_core::model::{
    Account, Address, Draft, Label, LabelKind, ThreadSummary, system_label_display_name,
    system_labels,
};
use rumomail_core::query::{AccountScope, ThreadCursor};
use rumomail_core::service::MailService;
use rumomail_core::shared::SharedLabel;
use rumomail_core::store::MailStore;
use rumomail_core::time::Timestamp;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::Arc;

/// Most threads one call may act on.
pub const MAX_THREADS_PER_CALL: usize = 100;
/// Most recipients (To + Cc + Bcc) of one outgoing message.
pub const MAX_RECIPIENTS: usize = 100;
/// Longest accepted subject line.
pub const MAX_SUBJECT_CHARS: usize = 998;
/// Longest accepted outgoing body.
pub const MAX_BODY_CHARS: usize = 500_000;

/// Why a tool did not produce a result.
#[derive(Debug)]
pub(crate) enum ToolError {
    /// The arguments are wrong (unknown field, bad value, unknown account,
    /// label, thread...). Audited as `InvalidArguments`.
    Invalid(String),
    /// The arguments were fine and the action failed. Audited as `Error`.
    Failed(String),
}

impl ToolError {
    pub fn invalid(message: impl Into<String>) -> Self {
        ToolError::Invalid(message.into())
    }
    pub fn message(&self) -> &str {
        match self {
            ToolError::Invalid(m) | ToolError::Failed(m) => m,
        }
    }
}

impl From<rumomail_core::Error> for ToolError {
    fn from(e: rumomail_core::Error) -> Self {
        match e {
            rumomail_core::Error::NotFound(what) => {
                ToolError::Invalid(format!("not found: {what}"))
            }
            rumomail_core::Error::Invalid(message) => ToolError::Invalid(message),
            other => ToolError::Failed(other.to_string()),
        }
    }
}

pub(crate) type ToolResult<T> = Result<T, ToolError>;

/// A successful tool result.
pub(crate) struct Output {
    /// A JSON object.
    pub value: Value,
    /// Whether `value` contains text taken from e-mail (the guard then adds
    /// the untrusted-content notice).
    pub untrusted: bool,
}

impl Output {
    pub fn trusted(value: Value) -> Self {
        Self {
            value,
            untrusted: false,
        }
    }
    pub fn untrusted(value: Value) -> Self {
        Self {
            value,
            untrusted: true,
        }
    }
}

/// What the user is asked to approve for a guarded tool.
pub(crate) struct Confirm {
    pub summary: String,
    pub details: Vec<ConfirmationDetail>,
    /// Resolved state the approval is bound to in addition to the arguments
    /// (e.g. the content of the draft `send_draft` names), so that changing
    /// it after the user approved invalidates the approval.
    pub binding: Value,
}

pub(crate) type RunFn = Box<dyn FnOnce(&Ctx) -> ToolResult<Output> + Send>;

/// A validated, resolved tool call that has not run yet.
pub(crate) struct Plan {
    pub account: Option<AccountId>,
    /// Audit summary: ids, counts, label names, recipients, outgoing subject.
    /// Never message content.
    pub audit: String,
    /// `Some` for guarded tools.
    pub confirm: Option<Confirm>,
    pub run: RunFn,
}

/// Drafts created through MCP get a `local:` id that the sync worker later
/// replaces with Gmail's id. Agents keep using the id they were given, so we
/// remember enough to find the draft again after the rebind.
#[derive(Default)]
pub(crate) struct DraftAliases {
    created: Mutex<HashMap<(AccountId, DraftId), Timestamp>>,
}

impl DraftAliases {
    const MAX: usize = 2000;

    pub fn remember(&self, draft: &Draft) {
        let mut map = self.created.lock();
        if map.len() >= Self::MAX {
            map.clear();
        }
        map.insert((draft.account_id, draft.id.clone()), draft.created_at);
    }

    fn created_at(&self, account: AccountId, id: &DraftId) -> Option<Timestamp> {
        self.created.lock().get(&(account, id.clone())).copied()
    }
}

/// Everything a tool may touch.
pub(crate) struct Ctx {
    pub service: Arc<dyn MailService>,
    pub store: Arc<dyn MailStore>,
    pub cfg: McpConfig,
    pub redactor: Redactor,
    pub drafts: Arc<DraftAliases>,
    /// What this call changed, for the canvas "actions taken" record.
    pub journal: Journal,
    /// The local activity log, with the source to record (`Mcp` or
    /// `Canvas`).
    pub activity: Option<(
        Arc<dyn rumomail_core::learn::ActivitySink>,
        rumomail_core::learn::ActivitySource,
    )>,
    /// Whether results may carry what the user wrote about people in the
    /// CRM (company, title, tags in `list_contacts`). Off for a scheduled
    /// canvas run nobody asked for: its results go to the model provider
    /// unattended. `get_contact`, the explicit "everything about this
    /// person" tool, is a Read tool for MCP clients and is not offered to
    /// the canvas agent at all.
    pub share_crm: bool,
}

/// **(Round 4)** What one tool call did: the undo actions of every
/// `MailService::apply` it made (in order), the threads they touched, the
/// receipts' descriptions and a draft it created. Filled by
/// [`Ctx::apply`] and the draft tools; read by the guard after a canvas
/// call to report `CanvasMailAction`.
#[derive(Default)]
pub(crate) struct Journal {
    inner: Mutex<Recorded>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Recorded {
    pub undo: Vec<rumomail_core::mutation::MailAction>,
    pub threads: Vec<ThreadKey>,
    pub descriptions: Vec<String>,
    pub draft: Option<(AccountId, String)>,
}

impl Journal {
    pub fn take(&self) -> Recorded {
        std::mem::take(&mut self.inner.lock())
    }

    pub fn created_draft(&self, draft: &Draft) {
        self.inner.lock().draft = Some((draft.account_id, draft.id.as_str().to_owned()));
    }
}

impl Ctx {
    /// `MailService::apply`, recorded in the [`Journal`].
    pub fn apply(
        &self,
        action: &rumomail_core::mutation::MailAction,
    ) -> rumomail_core::Result<rumomail_core::mutation::ActionReceipt> {
        let receipt = self.service.apply(action)?;
        if let Some((sink, source)) = &self.activity
            && receipt.affected > 0
        {
            for note in rumomail_core::learn::notes_for_action(action, *source) {
                sink.note(note);
            }
        }
        let mut recorded = self.journal.inner.lock();
        // Undo restores in reverse order of what was done.
        let mut undo = receipt.undo.clone();
        undo.append(&mut recorded.undo);
        recorded.undo = undo;
        for key in action.threads() {
            if !recorded.threads.contains(key) {
                recorded.threads.push(key.clone());
            }
        }
        recorded.descriptions.push(receipt.description.clone());
        Ok(receipt)
    }
}

/// Validate and resolve a call. `args` must not contain `confirmation_id`
/// (the guard removes it).
pub(crate) fn plan(ctx: &Ctx, tool: &str, args: Value) -> ToolResult<Plan> {
    match tool {
        names::LIST_ACCOUNTS => read::list_accounts(ctx, args),
        names::LIST_LABELS => read::list_labels(ctx, args),
        names::LIST_THREADS => read::list_threads(ctx, args),
        names::SEARCH_THREADS => read::search_threads(ctx, args),
        names::GET_THREAD => read::get_thread(ctx, args),
        names::GET_MESSAGE => read::get_message(ctx, args),
        names::GET_ATTACHMENT => read::get_attachment(ctx, args),
        names::SYNC_NOW => read::sync_now(ctx, args),
        names::CREATE_DRAFT => write::create_draft(ctx, args),
        names::UPDATE_DRAFT => write::update_draft(ctx, args),
        names::MODIFY_LABELS => write::modify_labels(ctx, args),
        names::ARCHIVE => write::simple_action(ctx, args, write::Simple::Archive),
        names::MARK_READ => write::simple_action(ctx, args, write::Simple::Read(true)),
        names::MARK_UNREAD => write::simple_action(ctx, args, write::Simple::Read(false)),
        names::STAR => write::star(ctx, args),
        names::CREATE_LABEL => write::create_label(ctx, args),
        names::SET_LABEL_COLOR => write::set_label_color(ctx, args),
        names::SEND_DRAFT => write::send_draft(ctx, args),
        names::SEND_MESSAGE => write::send_message(ctx, args),
        names::REPLY => write::reply(ctx, args),
        names::TRASH => write::trash(ctx, args),
        names::DELETE_LABEL => write::delete_label(ctx, args),
        catalog::LIST_CONTACTS => read::list_contacts(ctx, args),
        catalog::GET_CONTACT => read::get_contact(ctx, args),
        catalog::SNOOZE => write::snooze(ctx, args),
        catalog::UNSNOOZE => write::unsnooze(ctx, args),
        catalog::MUTE => write::mute(ctx, args),
        catalog::LIST_OUTBOX => outbox::list_outbox(ctx, args),
        catalog::RETRY_MUTATION => outbox::retry_mutation(ctx, args),
        catalog::SCHEDULE_SEND => outbox::schedule_send(ctx, args),
        catalog::CANCEL_SCHEDULED => outbox::cancel_scheduled(ctx, args),
        catalog::LIST_FILTERS => rules::list_filters(ctx, args),
        catalog::CREATE_FILTER => rules::create_filter(ctx, args),
        catalog::DELETE_FILTER => rules::delete_filter(ctx, args),
        catalog::UNSUBSCRIBE => rules::unsubscribe(ctx, args),
        catalog::LIST_WAITING => read::list_waiting(ctx, args),
        other => Err(ToolError::invalid(format!("unknown tool: {other}"))),
    }
}

// ---------------------------------------------------------------------------
// Argument helpers
// ---------------------------------------------------------------------------

/// Deserialize the arguments object into a typed struct. All argument
/// structs use `deny_unknown_fields`, so a misspelt argument is an error
/// rather than silently ignored.
pub(crate) fn parse<T: DeserializeOwned>(args: Value) -> ToolResult<T> {
    serde_json::from_value(args).map_err(|e| ToolError::Invalid(format!("invalid arguments: {e}")))
}

pub(crate) fn clamp_limit(limit: Option<u32>, default: u32, max: u32) -> u32 {
    limit.unwrap_or(default).clamp(1, max)
}

/// Opaque pagination cursor handed to clients.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) enum Cursor {
    /// Keyset position in a thread list.
    #[serde(rename = "a")]
    After(ThreadCursor),
    /// Row offset (labels, messages of a thread).
    #[serde(rename = "o")]
    Offset(u64),
    /// Gmail page token of a remote search.
    #[serde(rename = "r")]
    Remote(String),
}

impl Cursor {
    pub fn encode(&self) -> String {
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(self).unwrap_or_default())
    }

    pub fn decode(text: &str) -> ToolResult<Cursor> {
        let bad = || ToolError::invalid("invalid cursor (use next_cursor from a previous result)");
        if text.len() > 4096 {
            return Err(bad());
        }
        let bytes = URL_SAFE_NO_PAD.decode(text.trim()).map_err(|_| bad())?;
        serde_json::from_slice(&bytes).map_err(|_| bad())
    }

    pub fn offset(cursor: Option<&str>) -> ToolResult<u64> {
        match cursor {
            None => Ok(0),
            Some(text) => match Cursor::decode(text)? {
                Cursor::Offset(n) => Ok(n),
                _ => Err(ToolError::invalid(
                    "this cursor belongs to a different tool",
                )),
            },
        }
    }
}

/// No control characters (in particular no CR/LF: header injection).
pub(crate) fn single_line(what: &str, value: &str, max_chars: usize) -> ToolResult<String> {
    if value.chars().any(char::is_control) {
        return Err(ToolError::invalid(format!(
            "{what} must not contain line breaks or control characters"
        )));
    }
    if value.chars().count() > max_chars {
        return Err(ToolError::invalid(format!(
            "{what} is too long (max {max_chars} characters)"
        )));
    }
    Ok(value.trim().to_owned())
}

pub(crate) fn parse_addresses(what: &str, list: &[String]) -> ToolResult<Vec<Address>> {
    let mut out: Vec<Address> = Vec::with_capacity(list.len());
    for item in list {
        let item = single_line(what, item, 512)?;
        let address = Address::parse(&item).ok_or_else(|| {
            ToolError::invalid(format!(
                "{what}: \"{item}\" is not an e-mail address (use \"user@example.com\" or \"Name <user@example.com>\")"
            ))
        })?;
        if !out.iter().any(|a| a.same_mailbox(&address.email)) {
            out.push(address);
        }
    }
    Ok(out)
}

pub(crate) fn check_body(body: &str) -> ToolResult<()> {
    if body.chars().count() > MAX_BODY_CHARS {
        return Err(ToolError::invalid(format!(
            "body is too long (max {MAX_BODY_CHARS} characters)"
        )));
    }
    Ok(())
}

/// An absolute time given by the client: RFC 3339 with an explicit UTC
/// offset (`2026-12-24T08:30:00+01:00`, `2026-12-24T07:30:00Z`). A time
/// without an offset is refused rather than guessed at: the server does not
/// know which zone the agent means.
pub(crate) fn parse_time(what: &str, text: &str) -> ToolResult<Timestamp> {
    parse_rfc3339(text.trim()).ok_or_else(|| {
        ToolError::invalid(format!(
            "{what} must be an RFC 3339 date-time with a UTC offset, e.g. \"2026-12-24T08:30:00+01:00\" or \"2026-12-24T07:30:00Z\""
        ))
    })
}

fn parse_rfc3339(t: &str) -> Option<Timestamp> {
    if !t.is_ascii() || t.len() > 40 {
        return None;
    }
    let b = t.as_bytes();
    let num = |from: usize, to: usize| -> Option<i64> {
        let digits = t.get(from..to)?;
        if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        digits.parse().ok()
    };
    let at = |i: usize, c: u8| b.get(i) == Some(&c);
    let (year, month, day) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (hour, minute) = (num(11, 13)?, num(14, 16)?);
    if !(at(4, b'-') && at(7, b'-') && at(13, b':'))
        || !matches!(b.get(10), Some(b'T' | b't' | b' '))
    {
        return None;
    }
    let mut i = 16;
    let mut second = 0;
    if at(16, b':') {
        second = num(17, 19)?;
        i = 19;
        if at(19, b'.') {
            i = 20;
            while b.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
            if i == 20 {
                return None;
            }
        }
    }
    let offset_secs = match t.get(i..)? {
        "Z" | "z" => 0,
        rest => {
            let sign = match rest.as_bytes().first()? {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            if rest.len() != 6 || rest.as_bytes()[3] != b':' {
                return None;
            }
            let (h, m) = (num(i + 1, i + 3)?, num(i + 4, i + 6)?);
            if h > 23 || m > 59 {
                return None;
            }
            sign * (h * 3600 + m * 60)
        }
    };
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 {
        return None;
    }
    // A leap second is accepted and read as the last second of the minute.
    let second = match second {
        0..=59 => second,
        60 => 59,
        _ => return None,
    };
    let (month, day) = (month as u32, day as u32);
    let days = rumomail_core::search::days_from_civil(year, month, day);
    if rumomail_core::search::civil_from_days(days) != (year, month, day) {
        return None;
    }
    Some(Timestamp::from_secs(
        days * 86_400 + hour * 3600 + minute * 60 + second - offset_secs,
    ))
}

// ---------------------------------------------------------------------------
// Accounts
// ---------------------------------------------------------------------------

fn match_account<'a>(accounts: &'a [Account], spec: &str) -> ToolResult<&'a Account> {
    let spec = spec.trim();
    if let Ok(id) = spec.parse::<i64>()
        && let Some(a) = accounts.iter().find(|a| a.id.0 == id)
    {
        return Ok(a);
    }
    if let Some(a) = accounts.iter().find(|a| a.email.eq_ignore_ascii_case(spec)) {
        return Ok(a);
    }
    let by_alias: Vec<&Account> = accounts
        .iter()
        .filter(|a| {
            a.alias
                .as_deref()
                .is_some_and(|alias| alias.trim().to_lowercase() == spec.to_lowercase())
        })
        .collect();
    match by_alias.as_slice() {
        [one] => Ok(one),
        [] => Err(ToolError::invalid(format!(
            "unknown account \"{spec}\" (see list_accounts)"
        ))),
        _ => Err(ToolError::invalid(format!(
            "account alias \"{spec}\" is ambiguous; use the e-mail address"
        ))),
    }
}

/// The one account a call is about. May be omitted only when exactly one
/// account exists.
pub(crate) fn resolve_account(ctx: &Ctx, spec: Option<&str>) -> ToolResult<Account> {
    let accounts = ctx.store.list_accounts()?;
    match spec {
        Some(spec) => match_account(&accounts, spec).cloned(),
        None => match accounts.as_slice() {
            [only] => Ok(only.clone()),
            [] => Err(ToolError::invalid("no accounts are signed in to RumoMail")),
            _ => Err(ToolError::invalid(
                "\"account\" is required when more than one account exists (see list_accounts)",
            )),
        },
    }
}

/// Refuse, with the reason the app itself shows, a tool the account's
/// backend cannot serve (filters on an IMAP account, an OAuth grant without
/// the settings scope). Checked while planning, so nothing is asked of the
/// user for a call that could not run.
pub(crate) fn require_feature(ctx: &Ctx, account: &Account, feature: Feature) -> ToolResult<()> {
    match ctx
        .service
        .account_capabilities(account.id)?
        .availability(feature)
    {
        Availability::Available => Ok(()),
        Availability::NeedsReauthorization => Err(ToolError::invalid(format!(
            "{} has to be re-authorised in RumoMail (Settings > Accounts) before this is available: it was connected before RumoMail asked Google for permission to manage mail settings.",
            account.email
        ))),
        Availability::Unsupported { reason } => Err(ToolError::invalid(format!(
            "Not available for {}: {reason}",
            account.email
        ))),
    }
}

/// `None` means all accounts. Returns the scope and the accounts in it.
pub(crate) fn resolve_scope(
    ctx: &Ctx,
    spec: Option<&str>,
) -> ToolResult<(AccountScope, Vec<Account>)> {
    let accounts = ctx.store.list_accounts()?;
    match spec {
        Some(spec) => {
            let account = match_account(&accounts, spec)?.clone();
            Ok((AccountScope::One(account.id), vec![account]))
        }
        None => Ok((AccountScope::All, accounts)),
    }
}

// ---------------------------------------------------------------------------
// Labels
// ---------------------------------------------------------------------------

/// The labels of the accounts a call touches, for resolving names and for
/// showing names instead of Gmail's opaque ids.
pub(crate) struct LabelIndex {
    by_account: HashMap<AccountId, Vec<Label>>,
}

impl LabelIndex {
    pub fn load(ctx: &Ctx, accounts: &[Account]) -> ToolResult<Self> {
        let mut by_account = HashMap::new();
        for account in accounts {
            by_account.insert(account.id, ctx.store.list_labels(account.id)?);
        }
        Ok(Self { by_account })
    }

    pub fn labels(&self, account: AccountId) -> &[Label] {
        self.by_account.get(&account).map_or(&[], Vec::as_slice)
    }

    /// A label by id, name (Gmail's case-insensitive rule) or, for system
    /// labels, display name ("Inbox").
    pub fn find(&self, account: AccountId, spec: &str) -> Option<&Label> {
        let spec = spec.trim();
        let labels = self.labels(account);
        labels
            .iter()
            .find(|l| l.id.as_str() == spec)
            .or_else(|| {
                labels
                    .iter()
                    .find(|l| l.kind == LabelKind::User && label_names_match(&l.name, spec))
            })
            .or_else(|| {
                labels.iter().find(|l| {
                    l.kind == LabelKind::System
                        && (l.id.as_str().eq_ignore_ascii_case(spec)
                            || l.display_name().eq_ignore_ascii_case(spec))
                })
            })
    }

    /// What to show for a label id: the name for user labels, the id for
    /// system labels and for ids we do not know.
    pub fn display(&self, account: AccountId, id: &LabelId) -> String {
        match self.labels(account).iter().find(|l| &l.id == id) {
            Some(l) if l.kind == LabelKind::User => l.name.clone(),
            _ => id.as_str().to_owned(),
        }
    }
}

/// A system label id from an id or display name ("inbox", "Starred",
/// "all mail"), whether or not the cache lists it.
pub(crate) fn system_label_id(spec: &str) -> Option<&'static str> {
    use system_labels::*;
    const IDS: [&str; 15] = [
        INBOX,
        SENT,
        DRAFT,
        TRASH,
        SPAM,
        STARRED,
        UNREAD,
        IMPORTANT,
        CHAT,
        CATEGORY_PERSONAL,
        CATEGORY_SOCIAL,
        CATEGORY_PROMOTIONS,
        CATEGORY_UPDATES,
        CATEGORY_FORUMS,
        ALL_MAIL,
    ];
    let spec = spec.trim();
    IDS.into_iter().find(|id| {
        id.eq_ignore_ascii_case(spec)
            || system_label_display_name(id).is_some_and(|n| n.eq_ignore_ascii_case(spec))
    })
}

/// Shared labels; an implementation without them counts as having none.
pub(crate) fn shared_labels(ctx: &Ctx) -> Vec<SharedLabel> {
    ctx.store.list_shared_labels().unwrap_or_default()
}

/// A shared label by `shared:<name>`, name or numeric id.
pub(crate) fn find_shared<'a>(shared: &'a [SharedLabel], spec: &str) -> Option<&'a SharedLabel> {
    let spec = spec.trim();
    let spec = spec.strip_prefix("shared:").unwrap_or(spec).trim();
    shared
        .iter()
        .find(|s| label_names_match(&s.name, spec))
        .or_else(|| {
            spec.parse::<i64>()
                .ok()
                .and_then(|id| shared.iter().find(|s| s.id == SharedLabelId(id)))
        })
}

// ---------------------------------------------------------------------------
// Threads
// ---------------------------------------------------------------------------

/// Parse and de-duplicate `thread_ids`, and make sure every thread is in the
/// cache. Returns the summaries in the order given.
pub(crate) fn resolve_threads(
    ctx: &Ctx,
    account: AccountId,
    ids: &[String],
) -> ToolResult<Vec<ThreadSummary>> {
    if ids.is_empty() {
        return Err(ToolError::invalid("thread_ids must not be empty"));
    }
    if ids.len() > MAX_THREADS_PER_CALL {
        return Err(ToolError::invalid(format!(
            "too many thread_ids (max {MAX_THREADS_PER_CALL} per call)"
        )));
    }
    let mut keys: Vec<ThreadKey> = Vec::with_capacity(ids.len());
    for id in ids {
        let id = id.trim();
        if id.is_empty() || id.len() > 256 || id.chars().any(char::is_control) {
            return Err(ToolError::invalid("thread_ids contains an invalid id"));
        }
        let key = ThreadKey::new(account, ThreadId::new(id));
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    let found = ctx.store.get_thread_summaries(&keys)?;
    let mut out = Vec::with_capacity(keys.len());
    for key in &keys {
        match found.iter().find(|s| &s.key == key) {
            Some(s) => out.push(s.clone()),
            None => {
                return Err(ToolError::invalid(format!(
                    "unknown thread \"{}\" in this account",
                    key.thread_id
                )));
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Drafts
// ---------------------------------------------------------------------------

/// A draft by the id the client knows, following a `local:` id to the id
/// Gmail assigned if the draft has been uploaded since.
pub(crate) fn find_draft(ctx: &Ctx, account: AccountId, id: &str) -> ToolResult<Draft> {
    let id = DraftId::new(id.trim());
    if let Some(draft) = ctx.store.get_draft(account, &id)? {
        return Ok(draft);
    }
    if let Some(created_at) = ctx.drafts.created_at(account, &id) {
        let candidates: Vec<Draft> = ctx
            .store
            .list_drafts(AccountScope::One(account))?
            .into_iter()
            .filter(|d| d.created_at == created_at)
            .collect();
        if let [draft] = candidates.as_slice() {
            return Ok(draft.clone());
        }
    }
    Err(ToolError::invalid(format!(
        "unknown draft \"{id}\" in this account (it may have been sent or discarded)"
    )))
}

// ---------------------------------------------------------------------------
// JSON output helpers
// ---------------------------------------------------------------------------

/// RFC 3339 UTC, to the second.
pub(crate) fn iso(ts: Timestamp) -> String {
    let secs = ts.as_secs();
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = rumomail_core::search::civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

pub(crate) fn address(a: &Address) -> String {
    match a.name.as_deref().map(str::trim) {
        Some(name) if !name.is_empty() => format!("{name} <{}>", a.email),
        _ => a.email.clone(),
    }
}

pub(crate) fn addresses(list: &[Address]) -> Value {
    Value::Array(list.iter().map(|a| Value::String(address(a))).collect())
}

/// Insert unless the value is null, false, an empty string or an empty
/// array: results stay compact.
pub(crate) fn put(map: &mut Map<String, Value>, key: &str, value: Value) {
    let skip = match &value {
        Value::Null => true,
        Value::Bool(b) => !*b,
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        _ => false,
    };
    if !skip {
        map.insert(key.to_owned(), value);
    }
}

/// Labels as shown to clients: user labels by name, system labels by id,
/// without the ones already expressed as flags.
pub(crate) fn label_names(index: &LabelIndex, account: AccountId, ids: &[LabelId]) -> Value {
    Value::Array(
        ids.iter()
            .filter(|id| {
                !matches!(
                    id.as_str(),
                    system_labels::UNREAD | system_labels::STARRED | system_labels::IMPORTANT
                )
            })
            .map(|id| Value::String(index.display(account, id)))
            .collect(),
    )
}

pub(crate) fn account_ref(accounts: &[Account], id: AccountId) -> Value {
    match accounts.iter().find(|a| a.id == id) {
        Some(a) => Value::String(a.email.clone()),
        None => json!(id.0),
    }
}

pub(crate) fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

pub(crate) fn detail(label: &str, value: impl Into<String>) -> ConfirmationDetail {
    ConfirmationDetail {
        label: label.to_owned(),
        value: value.into(),
    }
}

/// Accepts either one string or a list of strings for address/label lists
/// (models often pass a single string).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(untagged)]
pub(crate) enum OneOrMany {
    #[default]
    None,
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    pub fn into_vec(self) -> Vec<String> {
        match self {
            OneOrMany::None => Vec::new(),
            OneOrMany::One(s) => vec![s],
            OneOrMany::Many(v) => v,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_dates() {
        assert_eq!(iso(Timestamp::from_secs(0)), "1970-01-01T00:00:00Z");
        assert_eq!(
            iso(Timestamp::from_secs(1_797_600_000)),
            "2026-12-18T13:20:00Z"
        );
        assert_eq!(iso(Timestamp::from_millis(-1)), "1969-12-31T23:59:59Z");
    }

    #[test]
    fn rfc3339_times() {
        let secs = |t: &str| parse_time("until", t).unwrap().as_secs();
        assert_eq!(secs("1970-01-01T00:00:00Z"), 0);
        assert_eq!(secs("2026-12-18T13:20:00Z"), 1_797_600_000);
        assert_eq!(secs("2026-12-18T14:20:00+01:00"), 1_797_600_000);
        assert_eq!(secs("2026-12-18T08:20:00-05:00"), 1_797_600_000);
        assert_eq!(secs(" 2026-12-18t13:20z "), 1_797_600_000);
        assert_eq!(secs("2026-12-18 13:20:00.250Z"), 1_797_600_000);
        assert_eq!(
            secs("2028-02-29T00:00:00Z"),
            secs("2028-03-01T00:00:00Z") - 86_400
        );
        // What it prints, it reads back.
        let now = Timestamp::from_secs(Timestamp::now().as_secs());
        assert_eq!(parse_time("t", &iso(now)).unwrap(), now);
        for bad in [
            "",
            "tomorrow",
            "2026-12-18",
            "2026-12-18T13:20:00",
            "2026-12-18T13:20:00+0100",
            "2026-02-30T10:00:00Z",
            "2026-13-01T10:00:00Z",
            "2026-12-18T24:00:00Z",
            "2026-12-18T13:60:00Z",
            "2026-12-18T13:20:00.Z",
            "2026-12-18T13:20:00+25:00",
            "2026-12-18T13:20:00Zjunk",
            "２０２６-12-18T13:20:00Z",
            "1797600000",
        ] {
            let e = parse_time("send_at", bad).unwrap_err();
            assert!(e.message().contains("send_at must be"), "{bad:?}");
        }
    }

    #[test]
    fn cursors_round_trip_and_reject_garbage() {
        let c = Cursor::Offset(40);
        assert_eq!(Cursor::decode(&c.encode()).unwrap(), c);
        assert_eq!(Cursor::offset(Some(&c.encode())).unwrap(), 40);
        assert_eq!(Cursor::offset(None).unwrap(), 0);
        let r = Cursor::Remote("tok".into());
        assert!(Cursor::offset(Some(&r.encode())).is_err());
        for bad in ["", "not base64!", "e30", &"A".repeat(5000)] {
            assert!(Cursor::decode(bad).is_err(), "{bad:.20}");
        }
    }

    #[test]
    fn addresses_are_validated_and_deduplicated() {
        let ok = parse_addresses(
            "to",
            &[
                "ada@example.com".into(),
                "Ada L <ADA@example.com>".into(),
                "Bob <bob@example.com>".into(),
            ],
        )
        .unwrap();
        assert_eq!(ok.len(), 2);
        assert_eq!(address(&ok[1]), "Bob <bob@example.com>");
        for bad in ["not an address", "a@b.c\r\nBcc: evil@example.com", ""] {
            assert!(parse_addresses("to", &[bad.into()]).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn subjects_cannot_inject_headers() {
        assert!(single_line("subject", "Hi\r\nBcc: x@y.z", 100).is_err());
        assert!(single_line("subject", &"x".repeat(101), 100).is_err());
        assert_eq!(single_line("subject", "  Hi  ", 100).unwrap(), "Hi");
    }

    #[test]
    fn system_labels_by_name() {
        assert_eq!(system_label_id("inbox"), Some("INBOX"));
        assert_eq!(system_label_id("All Mail"), Some("ROMAIL_ALL"));
        assert_eq!(system_label_id("Drafts"), Some("DRAFT"));
        assert_eq!(system_label_id("Work"), None);
    }

    #[test]
    fn one_or_many() {
        #[derive(Deserialize)]
        struct A {
            #[serde(default)]
            to: OneOrMany,
        }
        let a: A = serde_json::from_value(json!({"to": "x@y.z"})).unwrap();
        assert_eq!(a.to.into_vec(), vec!["x@y.z"]);
        let a: A = serde_json::from_value(json!({"to": ["a@y.z", "b@y.z"]})).unwrap();
        assert_eq!(a.to.into_vec().len(), 2);
        let a: A = serde_json::from_value(json!({})).unwrap();
        assert!(a.to.into_vec().is_empty());
    }
}
