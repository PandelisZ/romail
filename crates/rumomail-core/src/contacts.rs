//! Contacts derived from mail.
//!
//! RumoMail has no address book of its own and reads none: a contact is a
//! correspondent seen in cached mail, aggregated **by address across
//! accounts**. The store maintains the per-account rows on message upsert
//! (the `contacts` table that already feeds composer autocomplete) and
//! answers `MailStore::list_contacts` / `get_contact` from them.
//!
//! Ranking ([`Contact::score`]) is by how much the user writes *to* someone,
//! then how much they hear from them, with a recency boost, so the people
//! the user actually corresponds with come first and bulk senders sink.
//!
//! **VIPs (A18).** The user can mark a contact a VIP ([`Contact::vip`]):
//! mail from the address always produces a notification. The flag is
//! local (`MailStore::set_vip`, `MailService::set_vip`) and keyed by the
//! normalised address ([`normalize_email`]), so it covers every account.
//!
//! A contact's conversations are an ordinary list view:
//! [`Contact::thread_query`] (`MailboxView::Contact`), so the per-contact
//! list reuses the thread list, paging and keyboard handling unchanged.
//!
//! **CRM.** On top of what mail says, the user can keep their own record of
//! a person ([`ContactMeta`]: company, title, phone, website, notes, tags
//! and free key/value fields), merge several addresses into one person
//! (aliases pointing at a primary address) and hide an address from composer
//! suggestions. All of it is keyed by the normalised address, never by
//! account, so it survives account removal and mail leaving the cache, and
//! none of it is ever sent to a mail server. [`CrmEntry`] is a row of the
//! people list (mail counts folded over aliases, plus the user's data);
//! [`ContactStats`] describes the correspondence with one person and is
//! computed on demand. [`PersonContext`] is what the AI may read about the
//! people in a thread: text the user wrote, kept within a small budget.

use crate::ids::{AccountId, MessageId, ThreadId};
use crate::query::{AccountScope, MailboxView, ThreadQuery};
use crate::time::Timestamp;
use serde::{Deserialize, Serialize};

/// One correspondent.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contact {
    /// Lower-cased address: the contact's identity.
    pub email: String,
    /// The most recently seen non-empty display name.
    pub name: Option<String>,
    /// Messages the user sent to this address (To/Cc/Bcc of sent mail).
    pub sent_count: u32,
    /// Messages received from this address.
    pub received_count: u32,
    /// Date of the newest message exchanged.
    pub last_seen: Timestamp,
    /// Accounts in which this correspondent appears.
    pub accounts: Vec<AccountId>,
    /// **(A18)** The user marked this person a VIP: new mail from the
    /// address is always announced, whatever the notification rules say
    /// ([`crate::notify::should_notify_sender`]). Kept on this Mac only, per
    /// address across accounts (`MailStore::set_vip`).
    #[serde(default)]
    pub vip: bool,
}

impl Contact {
    /// Name if known, else the address.
    pub fn display(&self) -> &str {
        match self.name.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() => name,
            _ => &self.email,
        }
    }

    /// Up to two initials for the avatar.
    pub fn initials(&self) -> String {
        let source = self.display();
        let mut letters: Vec<char> = source
            .split(|c: char| c.is_whitespace() || c == '.' || c == '_' || c == '-')
            .filter_map(|word| word.chars().find(|c| c.is_alphanumeric()))
            .take(2)
            .collect();
        if letters.is_empty() {
            letters.extend(source.chars().find(|c| c.is_alphanumeric()));
        }
        letters.into_iter().flat_map(char::to_uppercase).collect()
    }

    /// Frequency rank, higher first. Sent mail counts four times as much as
    /// received mail; contact within the last 30 days doubles the score and
    /// within the last year adds half.
    pub fn score(&self, now: Timestamp) -> u64 {
        const DAY_MS: i64 = 86_400_000;
        let base = u64::from(self.sent_count) * 4 + u64::from(self.received_count);
        let age_days = (now.as_millis() - self.last_seen.as_millis()).max(0) / DAY_MS;
        match age_days {
            0..=30 => base * 2,
            31..=365 => base + base / 2,
            _ => base,
        }
    }

    /// Whether this looks like a machine sender (`no-reply@`, `notifications@`
    /// …) the user never wrote to; the contacts view hides these unless
    /// asked.
    pub fn is_automated(&self) -> bool {
        if self.sent_count > 0 {
            return false;
        }
        let local = self.email.split('@').next().unwrap_or("");
        let compact: String = local
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_lowercase();
        [
            "noreply",
            "donotreply",
            "notification",
            "notifications",
            "mailer",
            "mailerdaemon",
            "bounce",
            "bounces",
            "newsletter",
            "news",
            "updates",
            "alerts",
            "info",
            "support",
            "billing",
            "receipts",
            "postmaster",
        ]
        .iter()
        .any(|bot| {
            compact == *bot || compact.starts_with("noreply") || compact.starts_with("donotreply")
        })
    }

    /// The conversations with this contact, as a list query.
    pub fn thread_query(&self, scope: AccountScope) -> ThreadQuery {
        ThreadQuery::new(scope, MailboxView::Contact(self.email.clone()))
    }
}

/// The one normal form of a contact address: trimmed, lower-cased (the
/// identity of [`Contact::email`] and of a VIP).
pub fn normalize_email(email: &str) -> String {
    email.trim().to_lowercase()
}

/// How `MailStore::list_contacts` orders its result.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContactOrder {
    /// By [`Contact::score`].
    #[default]
    Frequency,
    /// Newest contact first.
    Recent,
    /// By display name, case-insensitively.
    Name,
    /// By the CRM company ([`ContactMeta::company`]), people without one
    /// last, then by display name. Plain [`Contact`]s have no company, so
    /// [`sort_contacts`] orders them by name.
    Company,
}

/// Parameters of `MailStore::list_contacts` (and `MailStore::list_crm`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactQuery {
    pub scope: AccountScope,
    /// Case-insensitive match on a word prefix of the name or address;
    /// empty = everyone. `list_crm` also matches the CRM display name,
    /// company and tags.
    pub filter: String,
    pub order: ContactOrder,
    /// Include senders for which [`Contact::is_automated`] holds.
    /// (`list_crm`: widens the default [`PeopleKind::People`] to `All`.)
    pub include_automated: bool,
    /// Clamped to 1..=500.
    pub limit: u32,
    pub offset: u32,
    /// CRM filters, applied by `MailStore::list_crm` only.
    #[serde(default)]
    pub filter_by: ContactFilter,
}

impl ContactQuery {
    pub fn top(scope: AccountScope, limit: u32) -> Self {
        Self {
            scope,
            filter: String::new(),
            order: ContactOrder::Frequency,
            include_automated: false,
            limit,
            offset: 0,
            filter_by: ContactFilter::default(),
        }
    }
}

/// Sort contacts in place by `order` (ties: newest first, then address), the
/// rule every `MailStore` implementation must reproduce.
pub fn sort_contacts(contacts: &mut [Contact], order: ContactOrder, now: Timestamp) {
    contacts.sort_by(|a, b| {
        let primary = match order {
            ContactOrder::Frequency => b.score(now).cmp(&a.score(now)),
            ContactOrder::Recent => b.last_seen.cmp(&a.last_seen),
            ContactOrder::Name | ContactOrder::Company => {
                a.display().to_lowercase().cmp(&b.display().to_lowercase())
            }
        };
        primary
            .then(b.last_seen.cmp(&a.last_seen))
            .then(a.email.cmp(&b.email))
    });
}

// ---------------------------------------------------------------------------
// CRM
// ---------------------------------------------------------------------------

/// One user-defined key/value line of a [`ContactMeta`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactField {
    pub key: String,
    pub value: String,
}

/// What the user wrote down about a person. Keyed by the normalised
/// primary address; local to this Mac.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactMeta {
    /// Normalised primary address.
    pub email: String,
    /// Overrides the name seen in mail.
    pub display_name: Option<String>,
    pub company: Option<String>,
    pub title: Option<String>,
    pub phone: Option<String>,
    pub website: Option<String>,
    pub notes: String,
    /// In the user's order.
    pub fields: Vec<ContactField>,
    /// Sorted case-insensitively, without case-insensitive duplicates; the
    /// case the user typed is kept.
    pub tags: Vec<String>,
    /// Never offer the primary address in composer autocomplete. Hiding
    /// is per address (`MailStore::set_suggestions_hidden`): an alias can
    /// be hidden on its own while the person stays suggested.
    pub hide_from_suggestions: bool,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

/// `text` cut to at most `max` characters (no marker).
fn cap_chars(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        None => text.to_owned(),
        Some((at, _)) => text[..at].to_owned(),
    }
}

/// Trimmed and capped, `None` when empty.
fn clean_opt(value: Option<String>, max: usize) -> Option<String> {
    value
        .map(|v| cap_chars(v.trim(), max).trim_end().to_owned())
        .filter(|v| !v.is_empty())
}

/// `2026-12-20` (UTC).
fn iso_date(ts: Timestamp) -> String {
    let (y, m, d) = crate::search::civil_from_days(ts.as_secs().div_euclid(86_400));
    format!("{y:04}-{m:02}-{d:02}")
}

impl ContactMeta {
    /// Characters of [`ContactMeta::notes`].
    pub const MAX_NOTES: usize = 20_000;
    /// Characters of any single scalar, field key or field value.
    pub const MAX_FIELD: usize = 1_000;
    pub const MAX_FIELDS: usize = 50;
    pub const MAX_TAGS: usize = 30;
    pub const MAX_TAG_LEN: usize = 40;

    /// An empty record for `email`.
    pub fn new(email: &str, now: Timestamp) -> Self {
        ContactMeta {
            email: normalize_email(email),
            created_at: now,
            updated_at: now,
            ..Default::default()
        }
    }

    /// The form the store keeps: everything trimmed, empty strings `None`,
    /// the address normalised, lengths capped, tags sorted and de-duplicated
    /// (ignoring case), fields without a key dropped and fields with the
    /// same key (ignoring case) collapsed to one: the last value wins, at
    /// the position of the first.
    pub fn sanitized(self) -> Self {
        let max = Self::MAX_FIELD;
        let mut tags: Vec<String> = Vec::new();
        for tag in &self.tags {
            let tag = cap_chars(tag.trim(), Self::MAX_TAG_LEN)
                .trim_end()
                .to_owned();
            if !tag.is_empty() && !tags.iter().any(|t| t.to_lowercase() == tag.to_lowercase()) {
                tags.push(tag);
            }
        }
        tags.truncate(Self::MAX_TAGS);
        tags.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()).then(a.cmp(b)));
        let mut fields: Vec<ContactField> = Vec::new();
        for field in &self.fields {
            let key = cap_chars(field.key.trim(), max).trim_end().to_owned();
            if key.is_empty() {
                continue;
            }
            let value = cap_chars(field.value.trim(), max).trim_end().to_owned();
            match fields
                .iter_mut()
                .find(|f| f.key.to_lowercase() == key.to_lowercase())
            {
                Some(existing) => existing.value = value,
                None => fields.push(ContactField { key, value }),
            }
        }
        fields.truncate(Self::MAX_FIELDS);
        ContactMeta {
            email: normalize_email(&self.email),
            display_name: clean_opt(self.display_name, max),
            company: clean_opt(self.company, max),
            title: clean_opt(self.title, max),
            phone: clean_opt(self.phone, max),
            website: clean_opt(self.website, max),
            notes: cap_chars(self.notes.trim(), Self::MAX_NOTES)
                .trim_end()
                .to_owned(),
            fields,
            tags,
            hide_from_suggestions: self.hide_from_suggestions,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }

    /// No user data at all (the address and timestamps aside), so the
    /// store's row can go.
    pub fn is_empty(&self) -> bool {
        self.display_name.is_none()
            && self.company.is_none()
            && self.title.is_none()
            && self.phone.is_none()
            && self.website.is_none()
            && self.notes.trim().is_empty()
            && self.fields.is_empty()
            && self.tags.is_empty()
            && !self.hide_from_suggestions
    }

    /// Whether [`ContactMeta::sanitized`] would drop anything of this
    /// record: notes longer than [`Self::MAX_NOTES`], more than
    /// [`Self::MAX_TAGS`] distinct tags or more than [`Self::MAX_FIELDS`]
    /// distinct field keys (case ignored, as `sanitized` folds them). A
    /// merge checks it before anything is written, so merging never loses
    /// data silently.
    pub fn exceeds_caps(&self) -> bool {
        let mut tags: Vec<String> = Vec::new();
        for tag in &self.tags {
            let tag = cap_chars(tag.trim(), Self::MAX_TAG_LEN)
                .trim_end()
                .to_lowercase();
            if !tag.is_empty() && !tags.contains(&tag) {
                tags.push(tag);
            }
        }
        let mut keys: Vec<String> = Vec::new();
        for field in &self.fields {
            let key = cap_chars(field.key.trim(), Self::MAX_FIELD)
                .trim_end()
                .to_lowercase();
            if !key.is_empty() && !keys.contains(&key) {
                keys.push(key);
            }
        }
        self.notes.trim().chars().count() > Self::MAX_NOTES
            || tags.len() > Self::MAX_TAGS
            || keys.len() > Self::MAX_FIELDS
    }

    /// Fold the record of a merged address (`alias`) into this one (the
    /// primary's): the primary's scalar values win, notes are joined under
    /// a `— merged from {alias} —` line, tags and fields are unions (the
    /// primary's field wins on the same key), and the earlier `created_at`
    /// is kept. Hiding from suggestions is per address and is not carried
    /// over: the primary keeps its own flag. The result is not sanitised;
    /// check [`ContactMeta::exceeds_caps`] before storing it.
    pub fn merged_with(self, alias: ContactMeta) -> ContactMeta {
        let mut out = self;
        let pick = |mine: &mut Option<String>, theirs: Option<String>| {
            if mine.is_none() {
                *mine = theirs;
            }
        };
        pick(&mut out.display_name, alias.display_name);
        pick(&mut out.company, alias.company);
        pick(&mut out.title, alias.title);
        pick(&mut out.phone, alias.phone);
        pick(&mut out.website, alias.website);
        let theirs = alias.notes.trim();
        if !theirs.is_empty() {
            let mine = out.notes.trim_end();
            out.notes = if mine.is_empty() {
                theirs.to_owned()
            } else {
                format!("{mine}\n\n— merged from {} —\n{theirs}", alias.email)
            };
        }
        out.tags.extend(alias.tags);
        for field in alias.fields {
            let key = field.key.to_lowercase();
            if !out.fields.iter().any(|f| f.key.to_lowercase() == key) {
                out.fields.push(field);
            }
        }
        if alias.created_at != Timestamp::ZERO
            && (out.created_at == Timestamp::ZERO || alias.created_at < out.created_at)
        {
            out.created_at = alias.created_at;
        }
        out
    }

    /// "Add Note…": append `"{yyyy-mm-dd} — {text}"` as a new paragraph.
    /// Blank text changes nothing.
    pub fn append_note(&mut self, text: &str, now: Timestamp) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        let paragraph = format!("{} — {text}", iso_date(now));
        let notes = self.notes.trim_end();
        self.notes = if notes.is_empty() {
            paragraph
        } else {
            format!("{notes}\n\n{paragraph}")
        };
        self.updated_at = now;
    }
}

/// One row of the people list: a person's mail counts (summed over their
/// aliases) and the user's data about them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrmEntry {
    /// Keyed by the primary address; zero counts when only CRM data exists.
    pub contact: Contact,
    pub display_name: Option<String>,
    pub company: Option<String>,
    pub title: Option<String>,
    pub tags: Vec<String>,
    pub has_notes: bool,
    /// Merged addresses, sorted; `contact.email` is not among them.
    pub aliases: Vec<String>,
    pub hide_from_suggestions: bool,
}

impl CrmEntry {
    /// The user's display name, else [`Contact::display`].
    pub fn display(&self) -> &str {
        match self.display_name.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() => name,
            _ => self.contact.display(),
        }
    }
}

/// Which people the people list shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeopleKind {
    /// Everyone but machine senders ([`Contact::is_automated`]).
    #[default]
    People,
    /// Only machine senders.
    Automated,
    All,
}

/// The people list's filter chips.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactFilter {
    #[serde(default)]
    pub vip_only: bool,
    #[serde(default)]
    pub has_notes: bool,
    /// Case-insensitive.
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub kind: PeopleKind,
}

impl ContactFilter {
    pub fn matches(&self, e: &CrmEntry) -> bool {
        if self.vip_only && !e.contact.vip {
            return false;
        }
        if self.has_notes && !e.has_notes {
            return false;
        }
        if let Some(tag) = self.tag.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
            let tag = tag.to_lowercase();
            if !e.tags.iter().any(|t| t.to_lowercase() == tag) {
                return false;
            }
        }
        match self.kind {
            PeopleKind::People => !e.contact.is_automated(),
            PeopleKind::Automated => e.contact.is_automated(),
            PeopleKind::All => true,
        }
    }
}

/// Sort people list rows by `order`, like [`sort_contacts`] but with the
/// CRM display name and [`ContactOrder::Company`].
pub fn sort_crm(entries: &mut [CrmEntry], order: ContactOrder, now: Timestamp) {
    let company = |e: &CrmEntry| {
        e.company
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(str::to_lowercase)
    };
    entries.sort_by(|a, b| {
        let name = || a.display().to_lowercase().cmp(&b.display().to_lowercase());
        let primary = match order {
            ContactOrder::Frequency => b.contact.score(now).cmp(&a.contact.score(now)),
            ContactOrder::Recent => b.contact.last_seen.cmp(&a.contact.last_seen),
            ContactOrder::Name => name(),
            ContactOrder::Company => match (company(a), company(b)) {
                (Some(x), Some(y)) => x.cmp(&y).then_with(name),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => name(),
            },
        };
        primary
            .then(b.contact.last_seen.cmp(&a.contact.last_seen))
            .then(a.contact.email.cmp(&b.contact.email))
    });
}

/// The correspondence with one person (primary address and aliases),
/// computed on demand from the cached mail (Trash, Spam and drafts left
/// out).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactStats {
    /// Primary first, then aliases.
    pub emails: Vec<String>,
    pub first_contact: Option<Timestamp>,
    pub last_received: Option<Timestamp>,
    pub last_sent: Option<Timestamp>,
    /// Messages from them.
    pub received_messages: u32,
    /// Messages from the user to them.
    pub sent_messages: u32,
    /// Distinct conversations.
    pub threads: u32,
    /// Median seconds they take to answer the user; `None` below 3 samples.
    pub their_reply_secs: Option<i64>,
    /// Median seconds the user takes to answer them.
    pub my_reply_secs: Option<i64>,
    pub attachments_received: u32,
    pub attachments_received_bytes: u64,
    pub attachments_sent: u32,
    pub attachments_sent_bytes: u64,
}

/// A file a person sent (not inline images).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactAttachment {
    pub account_id: AccountId,
    pub thread_id: ThreadId,
    pub message_id: MessageId,
    pub filename: String,
    pub mime_type: String,
    pub size: u64,
    pub date: Timestamp,
}

/// What the AI may read about a person in a thread: text the **user**
/// wrote (context, not instructions).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersonContext {
    pub email: String,
    pub name: Option<String>,
    pub company: Option<String>,
    pub title: Option<String>,
    pub tags: Vec<String>,
    pub notes: String,
}

impl PersonContext {
    /// Characters this person takes in a prompt (roughly).
    pub fn chars(&self) -> usize {
        self.fixed_chars() + self.notes.chars().count()
    }

    fn fixed_chars(&self) -> usize {
        let opt = |v: &Option<String>| v.as_deref().map_or(0, |s| s.chars().count());
        self.email.chars().count()
            + opt(&self.name)
            + opt(&self.company)
            + opt(&self.title)
            + self
                .tags
                .iter()
                .map(|t| t.chars().count() + 2)
                .sum::<usize>()
    }
}

/// Characters per person (notes are cut first).
pub const PERSON_CONTEXT_MAX_PER: usize = 600;
/// Characters for everyone together.
pub const PERSON_CONTEXT_MAX_TOTAL: usize = 2_000;
pub const PERSON_CONTEXT_MAX_PEOPLE: usize = 8;

/// The [`PersonContext`]s of `metas` (in order) within `budget` characters
/// in all, at most [`PERSON_CONTEXT_MAX_PER`] each and at most
/// [`PERSON_CONTEXT_MAX_PEOPLE`] people. Records with nothing to say (only
/// the suggestion flag, say) are skipped. Notes are shortened (marked with
/// "…") before anyone is left out.
pub fn person_contexts(metas: &[ContactMeta], budget: usize) -> Vec<PersonContext> {
    let mut out = Vec::new();
    let mut used = 0usize;
    for meta in metas {
        if out.len() >= PERSON_CONTEXT_MAX_PEOPLE {
            break;
        }
        let meta = meta.clone().sanitized();
        let mut person = PersonContext {
            email: meta.email,
            name: meta.display_name,
            company: meta.company,
            title: meta.title,
            tags: meta.tags,
            notes: String::new(),
        };
        if person.name.is_none()
            && person.company.is_none()
            && person.title.is_none()
            && person.tags.is_empty()
            && meta.notes.is_empty()
        {
            continue;
        }
        let room = PERSON_CONTEXT_MAX_PER.min(budget.saturating_sub(used));
        let fixed = person.fixed_chars();
        if fixed > PERSON_CONTEXT_MAX_PER {
            continue;
        }
        if fixed > room {
            break;
        }
        let notes_room = room - fixed;
        let notes_len = meta.notes.chars().count();
        person.notes = if notes_len <= notes_room {
            meta.notes
        } else if notes_room >= 2 {
            format!("{}…", cap_chars(&meta.notes, notes_room - 1).trim_end())
        } else {
            String::new()
        };
        used += person.chars();
        out.push(person);
    }
    out
}

/// One message of the correspondence with a person, for
/// [`reply_medians`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReplySample {
    pub date: Timestamp,
    /// Sent by the user (else by the person).
    pub from_me: bool,
    /// `Message-ID` header.
    pub message_id: Option<String>,
    /// `In-Reply-To` header.
    pub in_reply_to: Option<String>,
}

/// Typical reply times: each message whose `In-Reply-To` names a message in
/// `samples` **from the other side** is one sample (the time between the
/// two). Returns `(their median, my median)` in seconds; each `None` with
/// fewer than three samples.
pub fn reply_medians(samples: &[ReplySample]) -> (Option<i64>, Option<i64>) {
    fn key(id: &str) -> String {
        id.trim()
            .trim_start_matches('<')
            .trim_end_matches('>')
            .to_lowercase()
    }
    let by_id: std::collections::HashMap<String, &ReplySample> = samples
        .iter()
        .filter_map(|s| s.message_id.as_deref().map(|id| (key(id), s)))
        .filter(|(id, _)| !id.is_empty())
        .collect();
    let mut theirs = Vec::new();
    let mut mine = Vec::new();
    for reply in samples {
        let Some(parent) = reply
            .in_reply_to
            .as_deref()
            .and_then(|id| by_id.get(&key(id)))
        else {
            continue;
        };
        if parent.from_me == reply.from_me {
            continue;
        }
        let secs = (reply.date.as_millis() - parent.date.as_millis()) / 1000;
        if secs < 0 {
            continue;
        }
        if reply.from_me {
            mine.push(secs);
        } else {
            theirs.push(secs);
        }
    }
    fn median(mut v: Vec<i64>) -> Option<i64> {
        if v.len() < 3 {
            return None;
        }
        v.sort_unstable();
        let mid = v.len() / 2;
        Some(if v.len() % 2 == 1 {
            v[mid]
        } else {
            (v[mid - 1] + v[mid]) / 2
        })
    }
    (median(theirs), median(mine))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contact(email: &str, name: Option<&str>, sent: u32, received: u32, last: i64) -> Contact {
        Contact {
            email: email.into(),
            name: name.map(Into::into),
            sent_count: sent,
            received_count: received,
            last_seen: Timestamp::from_secs(last),
            accounts: vec![AccountId(1)],
            vip: false,
        }
    }

    #[test]
    fn display_and_initials() {
        let c = contact("ada@example.com", Some("Ada King Lovelace"), 1, 1, 0);
        assert_eq!(c.display(), "Ada King Lovelace");
        assert_eq!(c.initials(), "AK");
        let c = contact("grace.hopper@example.com", Some("  "), 0, 1, 0);
        assert_eq!(c.display(), "grace.hopper@example.com");
        assert_eq!(c.initials(), "GH");
        assert_eq!(contact("x@y.z", Some("émile"), 0, 0, 0).initials(), "É");
        assert_eq!(contact("@", None, 0, 0, 0).initials(), "");
    }

    #[test]
    fn people_i_write_to_outrank_bulk_senders() {
        let now = Timestamp::from_secs(1_000 * 86_400);
        let day = |n: i64| (1_000 - n) * 86_400;
        let mut list = vec![
            contact("news@shop.example", Some("Shop"), 0, 300, day(1)),
            contact("ada@example.com", Some("Ada"), 60, 50, day(2)),
            contact("old@example.com", Some("Old Friend"), 60, 50, day(800)),
            contact("bob@example.com", Some("bob"), 2, 3, day(1)),
        ];
        sort_contacts(&mut list, ContactOrder::Frequency, now);
        let order: Vec<&str> = list.iter().map(|c| c.email.as_str()).collect();
        // 300 received in the last month still outranks everyone…
        assert_eq!(
            order,
            [
                "news@shop.example",
                "ada@example.com",
                "old@example.com",
                "bob@example.com"
            ]
        );
        assert_eq!(list[1].score(now), (60 * 4 + 50) * 2);
        assert_eq!(list[2].score(now), 60 * 4 + 50);
        // …which is why the contacts view hides machine senders by default.
        assert!(list[0].email == "news@shop.example" && list[0].is_automated());
        assert!(!list[1].is_automated());

        sort_contacts(&mut list, ContactOrder::Name, now);
        let names: Vec<&str> = list.iter().map(Contact::display).collect();
        assert_eq!(names, ["Ada", "bob", "Old Friend", "Shop"]);
        sort_contacts(&mut list, ContactOrder::Recent, now);
        assert_eq!(list[0].email, "bob@example.com", "tie broken by address");
        assert_eq!(list[3].email, "old@example.com");
    }

    #[test]
    fn automated_senders() {
        for email in [
            "no-reply@x.example",
            "noreply+abc@x.example",
            "do_not_reply@x.example",
            "notifications@github.example",
            "MAILER-DAEMON@x.example",
            "info@x.example",
        ] {
            assert!(contact(email, None, 0, 5, 0).is_automated(), "{email}");
        }
        assert!(!contact("informatics@x.example", None, 0, 5, 0).is_automated());
        assert!(!contact("ada@x.example", None, 0, 5, 0).is_automated());
        // Someone the user wrote to is a person, whatever the address says.
        assert!(!contact("support@x.example", None, 1, 5, 0).is_automated());
    }

    #[test]
    fn thread_query_is_a_search() {
        let c = contact("ada@example.com", None, 0, 0, 0);
        let q = c.thread_query(AccountScope::All);
        assert_eq!(q.view, MailboxView::Contact("ada@example.com".into()));
        let top = ContactQuery::top(AccountScope::All, 50);
        assert_eq!(top.order, ContactOrder::Frequency);
        assert!(!top.include_automated);
        assert_eq!(top.filter_by, ContactFilter::default());
    }

    // ---- CRM ----

    fn entry(email: &str, name: &str, company: Option<&str>) -> CrmEntry {
        CrmEntry {
            contact: contact(email, Some(name), 1, 1, 0),
            company: company.map(Into::into),
            ..Default::default()
        }
    }

    #[test]
    fn meta_sanitized_trims_caps_and_dedupes() {
        let meta = ContactMeta {
            email: "  Ada@Example.COM ".into(),
            display_name: Some("  Ada  ".into()),
            company: Some("   ".into()),
            title: Some("x".repeat(ContactMeta::MAX_FIELD + 10)),
            phone: None,
            website: Some(" https://ada.example ".into()),
            notes: format!("\n  {}  \n", "n".repeat(ContactMeta::MAX_NOTES + 5)),
            fields: vec![
                ContactField {
                    key: " Birthday ".into(),
                    value: " 1815 ".into(),
                },
                ContactField {
                    key: "  ".into(),
                    value: "dropped".into(),
                },
                ContactField {
                    key: "city".into(),
                    value: "London".into(),
                },
                ContactField {
                    key: "BIRTHDAY".into(),
                    value: "Dec 10".into(),
                },
            ],
            tags: vec![
                " vip ".into(),
                "Friend".into(),
                "VIP".into(),
                "".into(),
                "t".repeat(ContactMeta::MAX_TAG_LEN + 3),
                "alpha".into(),
            ],
            ..Default::default()
        }
        .sanitized();
        assert_eq!(meta.email, "ada@example.com");
        assert_eq!(meta.display_name.as_deref(), Some("Ada"));
        assert_eq!(meta.company, None);
        assert_eq!(
            meta.title.as_ref().unwrap().chars().count(),
            ContactMeta::MAX_FIELD
        );
        assert_eq!(meta.website.as_deref(), Some("https://ada.example"));
        assert_eq!(meta.notes.chars().count(), ContactMeta::MAX_NOTES);
        assert_eq!(
            meta.fields,
            vec![
                ContactField {
                    key: "Birthday".into(),
                    value: "Dec 10".into()
                },
                ContactField {
                    key: "city".into(),
                    value: "London".into()
                },
            ]
        );
        assert_eq!(
            meta.tags[..3],
            ["alpha".to_string(), "Friend".into(), "t".repeat(40)]
        );
        assert_eq!(meta.tags[3], "vip", "first spelling kept");
        assert_eq!(meta.tags.len(), 4);

        let many = ContactMeta {
            tags: (0..40).map(|i| format!("tag{i:02}")).collect(),
            fields: (0..60)
                .map(|i| ContactField {
                    key: format!("k{i}"),
                    value: "v".into(),
                })
                .collect(),
            ..Default::default()
        }
        .sanitized();
        assert_eq!(many.tags.len(), ContactMeta::MAX_TAGS);
        assert_eq!(many.fields.len(), ContactMeta::MAX_FIELDS);
    }

    #[test]
    fn meta_is_empty_ignores_timestamps_and_email() {
        let now = Timestamp::from_secs(1_000);
        let mut meta = ContactMeta::new(" A@B.C ", now);
        assert_eq!(meta.email, "a@b.c");
        assert_eq!(meta.created_at, now);
        assert!(meta.is_empty());
        meta.updated_at = Timestamp::from_secs(5_000);
        assert!(meta.is_empty());
        meta.hide_from_suggestions = true;
        assert!(!meta.is_empty());
        meta.hide_from_suggestions = false;
        meta.tags.push("x".into());
        assert!(!meta.is_empty());
        meta.tags.clear();
        meta.notes = "  ".into();
        assert!(meta.is_empty());
        meta.phone = Some("1".into());
        assert!(!meta.is_empty());
    }

    #[test]
    fn append_note_prefixes_date_and_separates_paragraphs() {
        // 2026-12-20 12:00 UTC.
        let now = Timestamp::from_secs(1_797_768_000);
        let mut meta = ContactMeta::new("a@b.c", Timestamp::ZERO);
        meta.append_note("  Met at the conference ", now);
        assert_eq!(meta.notes, "2026-12-20 — Met at the conference");
        assert_eq!(meta.updated_at, now);
        meta.append_note("   ", Timestamp::from_secs(1));
        assert_eq!(meta.updated_at, now, "blank notes change nothing");
        meta.notes.push_str("\n\n");
        meta.append_note("Prefers calls", now);
        assert_eq!(
            meta.notes,
            "2026-12-20 — Met at the conference\n\n2026-12-20 — Prefers calls"
        );
    }

    #[test]
    fn contact_order_company_puts_empty_last() {
        let mut list = vec![
            entry("z@x", "Zed", None),
            entry("b@x", "Bea", Some("acme")),
            entry("a@x", "Al", Some("  ")),
            entry("c@x", "Cy", Some("Acme")),
            entry("d@x", "Di", Some("Beta")),
        ];
        sort_crm(&mut list, ContactOrder::Company, Timestamp::ZERO);
        let order: Vec<&str> = list.iter().map(CrmEntry::display).collect();
        assert_eq!(order, ["Bea", "Cy", "Di", "Al", "Zed"]);
        list[4].display_name = Some("Aaron".into());
        sort_crm(&mut list, ContactOrder::Name, Timestamp::ZERO);
        assert_eq!(list[0].display(), "Aaron", "the CRM name sorts");
        // Plain contacts have no company: by name.
        let mut plain = vec![
            contact("b@x", Some("B"), 0, 0, 0),
            contact("a@x", Some("A"), 0, 0, 0),
        ];
        sort_contacts(&mut plain, ContactOrder::Company, Timestamp::ZERO);
        assert_eq!(plain[0].email, "a@x");
    }

    #[test]
    fn contact_filter_vip_notes_tag_kind() {
        let mut person = entry("ada@example.com", "Ada", None);
        let robot = CrmEntry {
            contact: contact("no-reply@shop.example", None, 0, 9, 0),
            ..Default::default()
        };
        let all = ContactFilter::default();
        assert!(all.matches(&person));
        assert!(!all.matches(&robot), "people by default");
        let automated = ContactFilter {
            kind: PeopleKind::Automated,
            ..Default::default()
        };
        assert!(automated.matches(&robot) && !automated.matches(&person));
        let everyone = ContactFilter {
            kind: PeopleKind::All,
            ..Default::default()
        };
        assert!(everyone.matches(&robot) && everyone.matches(&person));

        let vip = ContactFilter {
            vip_only: true,
            ..Default::default()
        };
        assert!(!vip.matches(&person));
        person.contact.vip = true;
        assert!(vip.matches(&person));

        let notes = ContactFilter {
            has_notes: true,
            ..Default::default()
        };
        assert!(!notes.matches(&person));
        person.has_notes = true;
        assert!(notes.matches(&person));

        let tag = ContactFilter {
            tag: Some("Investor".into()),
            ..Default::default()
        };
        assert!(!tag.matches(&person));
        person.tags = vec!["investor".into()];
        assert!(tag.matches(&person));
    }

    fn sample(secs: i64, me: bool, id: &str, parent: Option<&str>) -> ReplySample {
        ReplySample {
            date: Timestamp::from_secs(secs),
            from_me: me,
            message_id: Some(format!("<{id}@x>")),
            in_reply_to: parent.map(|p| format!("<{p}@x>")),
        }
    }

    #[test]
    fn reply_medians_pairs_direction_flips_only() {
        let samples = vec![
            sample(0, false, "a", None),
            sample(100, true, "b", Some("a")),     // me: 100
            sample(400, false, "c", Some("b")),    // them: 300
            sample(500, false, "d", Some("c")),    // same side: ignored
            sample(1_000, true, "e", Some("d")),   // me: 500
            sample(1_600, false, "f", Some("e")),  // them: 600
            sample(1_900, true, "g", Some("f")),   // me: 300
            sample(2_800, false, "h", Some("g")),  // them: 900
            sample(3_000, true, "i", Some("zzz")), // unknown parent
        ];
        assert_eq!(reply_medians(&samples), (Some(600), Some(300)));
    }

    #[test]
    fn reply_medians_none_below_three_samples() {
        let samples = vec![
            sample(0, false, "a", None),
            sample(60, true, "b", Some("a")),
            sample(120, false, "c", Some("b")),
            sample(180, true, "d", Some("c")),
        ];
        assert_eq!(reply_medians(&samples), (None, None));
        assert_eq!(reply_medians(&[]), (None, None));
        // Even count: the mean of the middle two.
        let samples = vec![
            sample(0, false, "a", None),
            sample(10, true, "b", Some("a")),
            sample(20, false, "c", None),
            sample(40, true, "d", Some("c")),
            sample(50, false, "e", None),
            sample(80, true, "f", Some("e")),
            sample(90, false, "g", None),
            sample(130, true, "h", Some("g")),
        ];
        assert_eq!(reply_medians(&samples).1, Some(25));
    }

    #[test]
    fn exceeds_caps_spots_what_sanitized_would_cut() {
        let mut meta = ContactMeta::new("a@x", Timestamp::ZERO);
        assert!(!meta.exceeds_caps());
        meta.notes = "n".repeat(ContactMeta::MAX_NOTES);
        assert!(!meta.exceeds_caps());
        meta.notes.push('n');
        assert!(meta.exceeds_caps());
        meta.notes.clear();
        meta.tags = (0..ContactMeta::MAX_TAGS)
            .map(|i| format!("t{i}"))
            .collect();
        meta.tags.push("T0".into());
        assert!(!meta.exceeds_caps(), "a case-insensitive repeat is not new");
        meta.tags.push("one more".into());
        assert!(meta.exceeds_caps());
        meta.tags.clear();
        meta.fields = (0..=ContactMeta::MAX_FIELDS)
            .map(|i| ContactField {
                key: format!("k{i}"),
                value: String::new(),
            })
            .collect();
        assert!(meta.exceeds_caps());
        // Merging keeps the primary's hidden flag only.
        let mut alias = ContactMeta::new("b@x", Timestamp::ZERO);
        alias.hide_from_suggestions = true;
        let merged = ContactMeta::new("a@x", Timestamp::ZERO).merged_with(alias);
        assert!(!merged.hide_from_suggestions);
    }

    #[test]
    fn person_contexts_respects_per_person_total_and_people_caps() {
        let meta = |i: usize, notes: usize| ContactMeta {
            email: format!("p{i}@x.example"),
            company: Some("Acme".into()),
            notes: "n".repeat(notes),
            ..Default::default()
        };
        // Per person: notes are cut, marked.
        let out = person_contexts(&[meta(0, 5_000)], 10_000);
        assert_eq!(out.len(), 1);
        assert!(out[0].chars() <= PERSON_CONTEXT_MAX_PER);
        assert!(out[0].notes.ends_with('…'));
        // Nothing to say: skipped.
        let hidden = ContactMeta {
            email: "h@x".into(),
            hide_from_suggestions: true,
            ..Default::default()
        };
        assert!(person_contexts(&[hidden], 10_000).is_empty());
        // Total budget.
        let metas: Vec<ContactMeta> = (0..6).map(|i| meta(i, 1_000)).collect();
        let out = person_contexts(&metas, PERSON_CONTEXT_MAX_TOTAL);
        let total: usize = out.iter().map(PersonContext::chars).sum();
        assert!(total <= PERSON_CONTEXT_MAX_TOTAL, "{total}");
        assert!(out.len() >= 3 && out.len() < 6, "{}", out.len());
        // People cap.
        let metas: Vec<ContactMeta> = (0..20).map(|i| meta(i, 0)).collect();
        assert_eq!(
            person_contexts(&metas, 100_000).len(),
            PERSON_CONTEXT_MAX_PEOPLE
        );
    }

    #[test]
    fn contact_query_deserializes_without_filter_by() {
        let old = r#"{"scope":"all","filter":"","order":"frequency",
            "include_automated":false,"limit":10,"offset":0}"#;
        let q: ContactQuery = serde_json::from_str(old).unwrap();
        assert_eq!(q.filter_by, ContactFilter::default());
        assert_eq!(q.filter_by.kind, PeopleKind::People);
        let order: ContactOrder = serde_json::from_str("\"company\"").unwrap();
        assert_eq!(order, ContactOrder::Company);
    }
}
