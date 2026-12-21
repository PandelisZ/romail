//! Read tools. Results are compact JSON: no HTML, bodies as sanitised plain
//! text (from `MailService::render_body`), truncation always explicit.

use super::{
    Ctx, Cursor, LabelIndex, Output, Plan, ToolError, ToolResult, account_ref, address, addresses,
    clamp_limit, find_shared, iso, label_names, parse, put, resolve_account, resolve_scope,
    shared_labels, single_line, system_label_id,
};
use crate::redact::hide;
use rumomail_core::account::{ConnectionKind, Feature};
use rumomail_core::cancel::CancelToken;
use rumomail_core::contacts::{ContactMeta, ContactOrder, ContactQuery};
use rumomail_core::ids::{AccountId, MessageId, ThreadId, ThreadKey};
use rumomail_core::labels::ReservedLabel;
use rumomail_core::model::{
    Account, LabelKind, Message, MessageBody, ThreadDetail, ThreadSummary, system_labels,
};
use rumomail_core::otp::OneTimeCode;
use rumomail_core::query::{AccountScope, MailboxView, PageRequest, PageStart, ThreadQuery};
use rumomail_core::time::Timestamp;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::io::Read;

const DEFAULT_THREADS: u32 = 20;
const MAX_THREADS: u32 = 50;
const DEFAULT_LABELS: u32 = 200;
const MAX_LABELS: u32 = 500;
const DEFAULT_MESSAGES: u32 = 10;
const MAX_MESSAGES: u32 = 25;
const DEFAULT_BODY_CHARS: u32 = 4000;
const MAX_BODY_CHARS: u32 = 100_000;

// ---------------------------------------------------------------------------
// list_accounts
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoArgs {}

pub(super) fn list_accounts(_ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let NoArgs {} = parse(args)?;
    Ok(Plan {
        account: None,
        audit: String::new(),
        confirm: None,
        run: Box::new(|ctx| {
            let mut out = Vec::new();
            for a in ctx.store.list_accounts()? {
                let mut m = Map::new();
                m.insert("id".into(), json!(a.id.0));
                m.insert("email".into(), json!(a.email));
                put(&mut m, "alias", json!(a.alias));
                put(&mut m, "name", json!(a.display_name));
                m.insert("color".into(), json!(a.tag_color()));
                m.insert("signed_in".into(), json!(a.authenticated));
                // Every address the user sends as from this account (the
                // account's own first); all of them are "me".
                let identities: Vec<Value> = ctx
                    .store
                    .list_identities(AccountScope::One(a.id))
                    .unwrap_or_default()
                    .into_iter()
                    .map(|i| {
                        let mut id = Map::new();
                        id.insert("email".into(), json!(i.email));
                        put(&mut id, "name", json!(i.display_name(Some(&a))));
                        put(&mut id, "reply_to", json!(i.reply_to));
                        id.insert("default".into(), json!(i.is_default));
                        id.insert(
                            "source".into(),
                            json!(match i.source {
                                rumomail_core::identity::IdentitySource::Primary => "account",
                                rumomail_core::identity::IdentitySource::Gmail => "gmail",
                                rumomail_core::identity::IdentitySource::Manual => "manual",
                            }),
                        );
                        Value::Object(id)
                    })
                    .collect();
                m.insert("identities".into(), Value::Array(identities));
                // How the account is connected and what that rules out, so
                // an agent does not try what cannot work. Never the server
                // settings or any credential.
                if let Ok(caps) = ctx.service.account_capabilities(a.id) {
                    m.insert(
                        "connection".into(),
                        json!(match caps.kind {
                            ConnectionKind::GmailApi => "gmail_api",
                            ConnectionKind::ImapSmtp => "imap",
                        }),
                    );
                    let unavailable: Vec<&str> = [
                        (Feature::ServerFilters, "filters"),
                        (Feature::GmailSearch, "remote_search"),
                        (Feature::UserLabels, "snooze_and_mute"),
                        (Feature::RemoteLabelColors, "gmail_label_colors"),
                    ]
                    .into_iter()
                    .filter(|(feature, _)| !caps.supports(*feature))
                    .map(|(_, name)| name)
                    .collect();
                    put(&mut m, "unavailable", json!(unavailable));
                }
                if let Ok(Some(inbox)) = ctx.store.get_label(a.id, &system_labels::INBOX.into()) {
                    m.insert("inbox_unread".into(), json!(inbox.threads_unread));
                }
                let status = ctx.service.sync_status(a.id);
                m.insert("sync".into(), json!(status.phase));
                put(&mut m, "sync_error", json!(status.error));
                out.push(Value::Object(m));
            }
            Ok(Output::trusted(json!({ "accounts": out })))
        }),
    })
}

// ---------------------------------------------------------------------------
// list_labels
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListLabelsArgs {
    account: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
}

pub(super) fn list_labels(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: ListLabelsArgs = parse(args)?;
    let (scope, accounts) = resolve_scope(ctx, a.account.as_deref())?;
    let limit = clamp_limit(a.limit, DEFAULT_LABELS, MAX_LABELS) as usize;
    let offset = Cursor::offset(a.cursor.as_deref())? as usize;
    Ok(Plan {
        account: match scope {
            AccountScope::One(id) => Some(id),
            AccountScope::All => None,
        },
        audit: format!("limit={limit} offset={offset}"),
        confirm: None,
        run: Box::new(move |ctx| {
            let shared = shared_labels(ctx);
            // A shared label names all its accounts, also when the listing
            // itself is scoped to one of them.
            let every_account = ctx.store.list_accounts()?;
            let mut rows = Vec::new();
            for account in &accounts {
                for l in ctx.store.list_labels(account.id)? {
                    // (A12) RumoMail's reserved labels are not labels to list
                    // or apply; their views are `list_threads` "Snoozed" /
                    // "Muted".
                    if !l.is_system() && ReservedLabel::is_reserved_name(&l.name) {
                        continue;
                    }
                    let mut m = Map::new();
                    m.insert("account".into(), json!(account.email));
                    m.insert("id".into(), json!(l.id));
                    m.insert("name".into(), json!(l.display_name()));
                    m.insert(
                        "kind".into(),
                        json!(match l.kind {
                            LabelKind::System => "system",
                            LabelKind::User => "user",
                        }),
                    );
                    put(
                        &mut m,
                        "color",
                        json!(l.effective_color().map(|c| c.background.clone())),
                    );
                    m.insert("threads".into(), json!(l.threads_total));
                    m.insert("unread".into(), json!(l.threads_unread));
                    put(&mut m, "hidden", json!(!l.show_in_sidebar));
                    put(
                        &mut m,
                        "shared_label",
                        json!(
                            rumomail_core::shared::shared_label_of(&shared, account.id, &l.id)
                                .map(|s| s.name.clone())
                        ),
                    );
                    rows.push(Value::Object(m));
                }
            }
            let total = rows.len();
            let page: Vec<Value> = rows.into_iter().skip(offset).take(limit).collect();
            let mut out = Map::new();
            let end = offset + page.len();
            out.insert("labels".into(), Value::Array(page));
            if end < total {
                out.insert(
                    "next_cursor".into(),
                    json!(Cursor::Offset(end as u64).encode()),
                );
            }
            if offset == 0 {
                let shared_rows: Vec<Value> = shared
                    .iter()
                    .filter(|s| match scope {
                        AccountScope::All => true,
                        AccountScope::One(id) => s.includes_account(id),
                    })
                    .map(|s| {
                        let mut m = Map::new();
                        m.insert("id".into(), json!(s.id.0));
                        m.insert("name".into(), json!(s.name));
                        put(
                            &mut m,
                            "color",
                            json!(s.color.as_ref().map(|c| c.background.clone())),
                        );
                        m.insert(
                            "accounts".into(),
                            Value::Array(
                                s.accounts()
                                    .map(|id| account_ref(&every_account, id))
                                    .collect(),
                            ),
                        );
                        m.insert("threads".into(), json!(s.threads_total));
                        m.insert("unread".into(), json!(s.threads_unread));
                        Value::Object(m)
                    })
                    .collect();
                put(&mut out, "shared_labels", Value::Array(shared_rows));
            }
            Ok(Output::trusted(Value::Object(out)))
        }),
    })
}

// ---------------------------------------------------------------------------
// Thread rows
// ---------------------------------------------------------------------------

fn thread_row(
    accounts: &[Account],
    index: &LabelIndex,
    s: &ThreadSummary,
    codes: &[OneTimeCode],
) -> Value {
    let mut m = Map::new();
    m.insert("account".into(), account_ref(accounts, s.key.account_id));
    m.insert("thread_id".into(), json!(s.key.thread_id));
    m.insert("subject".into(), json!(hide(&s.subject, codes)));
    put(&mut m, "snippet", json!(hide(&s.snippet, codes)));
    put(&mut m, "participants", addresses(&s.participants));
    m.insert("date".into(), json!(iso(s.last_date)));
    m.insert("messages".into(), json!(s.message_count));
    put(&mut m, "unread", json!(s.unread));
    put(&mut m, "starred", json!(s.starred));
    put(&mut m, "important", json!(s.important));
    put(&mut m, "has_attachments", json!(s.has_attachments));
    put(&mut m, "has_draft", json!(s.has_draft));
    put(
        &mut m,
        "snoozed_until",
        json!(s.local.snoozed_until.map(iso)),
    );
    put(&mut m, "muted", json!(s.local.muted));
    put(
        &mut m,
        "labels",
        label_names(index, s.key.account_id, &s.label_ids),
    );
    put(&mut m, "one_time_code_hidden", json!(!codes.is_empty()));
    Value::Object(m)
}

fn thread_rows(
    ctx: &Ctx,
    accounts: &[Account],
    index: &LabelIndex,
    threads: &[ThreadSummary],
) -> Value {
    let now = Timestamp::now();
    Value::Array(
        threads
            .iter()
            .map(|s| {
                let codes =
                    ctx.redactor
                        .scan_summary(ctx.service.as_ref(), ctx.store.as_ref(), s, now);
                thread_row(accounts, index, s, &codes)
            })
            .collect(),
    )
}

fn page_start(cursor: Option<&str>) -> ToolResult<PageStart> {
    Ok(match cursor {
        None => PageStart::Top,
        Some(text) => match Cursor::decode(text)? {
            Cursor::After(c) => PageStart::After(c),
            Cursor::Offset(n) => PageStart::Offset(n),
            Cursor::Remote(_) => {
                return Err(ToolError::invalid(
                    "this cursor belongs to a remote search (pass remote: true)",
                ));
            }
        },
    })
}

// ---------------------------------------------------------------------------
// list_threads
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListThreadsArgs {
    account: Option<String>,
    label: Option<String>,
    shared_label: Option<String>,
    contact: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
}

/// "Snoozed" / "Muted" (or the labels' full names): RumoMail's own views,
/// which exist in every account under a different label id.
fn reserved_view(spec: &str) -> Option<ReservedLabel> {
    ReservedLabel::ALL
        .into_iter()
        .find(|r| spec.eq_ignore_ascii_case(r.title()))
        .or_else(|| ReservedLabel::from_name(spec))
}

pub(super) fn list_threads(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: ListThreadsArgs = parse(args)?;
    if a.label.is_some() && a.shared_label.is_some() {
        return Err(ToolError::invalid(
            "pass either \"label\" or \"shared_label\", not both",
        ));
    }
    if a.contact.is_some() && (a.label.is_some() || a.shared_label.is_some()) {
        return Err(ToolError::invalid(
            "\"contact\" cannot be combined with \"label\" or \"shared_label\"",
        ));
    }
    let (scope, accounts) = resolve_scope(ctx, a.account.as_deref())?;
    let index = LabelIndex::load(ctx, &accounts)?;
    let shared = shared_labels(ctx);
    let (view, shown) = if let Some(spec) = a.shared_label.as_deref() {
        let s = find_shared(&shared, spec)
            .ok_or_else(|| ToolError::invalid(format!("unknown shared label \"{spec}\"")))?;
        (MailboxView::SharedLabel(s.id), format!("shared:{}", s.name))
    } else if let Some(spec) = a.contact.as_deref() {
        let email = contact_address(spec)?;
        (
            MailboxView::Contact(email.clone()),
            format!("contact:{email}"),
        )
    } else {
        let spec = a.label.as_deref().unwrap_or(system_labels::INBOX).trim();
        if let Some(id) = system_label_id(spec) {
            (MailboxView::label(id), id.to_owned())
        } else if let Some(reserved) = reserved_view(spec) {
            (MailboxView::Reserved(reserved), reserved.name().to_owned())
        } else if let AccountScope::One(account) = scope
            && let Some(l) = index.find(account, spec)
        {
            (MailboxView::Label(l.id.clone()), l.name.clone())
        } else if let Some(s) = find_shared(&shared, spec) {
            (MailboxView::SharedLabel(s.id), format!("shared:{}", s.name))
        } else if scope == AccountScope::All
            && let Some(l) = accounts.iter().find_map(|acc| index.find(acc.id, spec))
        {
            // A user label by name across accounts: ids differ per account,
            // so go through the store's `label:` search, which resolves the
            // name in each account.
            let term = l.name.replace(' ', "-");
            (MailboxView::Search(format!("label:{term}")), l.name.clone())
        } else {
            return Err(ToolError::invalid(format!(
                "unknown label \"{spec}\" (see list_labels)"
            )));
        }
    };
    let limit = clamp_limit(a.limit, DEFAULT_THREADS, MAX_THREADS);
    let start = page_start(a.cursor.as_deref())?;
    let first_page = start == PageStart::Top;
    Ok(Plan {
        account: match scope {
            AccountScope::One(id) => Some(id),
            AccountScope::All => None,
        },
        audit: format!("label={shown} limit={limit}"),
        confirm: None,
        run: Box::new(move |ctx| {
            let query = ThreadQuery::new(scope, view);
            let page = ctx
                .store
                .list_threads(&query, &PageRequest { start, limit })?;
            let mut out = Map::new();
            out.insert(
                "threads".into(),
                thread_rows(ctx, &accounts, &index, &page.threads),
            );
            if let Some(next) = page.next {
                out.insert("next_cursor".into(), json!(Cursor::After(next).encode()));
            }
            if first_page && let Ok(total) = ctx.store.count_threads(&query) {
                out.insert("total".into(), json!(total));
            }
            Ok(Output::untrusted(Value::Object(out)))
        }),
    })
}

// ---------------------------------------------------------------------------
// list_waiting (A16)
// ---------------------------------------------------------------------------

/// Longest "older than" accepted: a year.
const MAX_WAITING_DAYS: u32 = 366;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListWaitingArgs {
    account: Option<String>,
    older_than_days: Option<u32>,
    limit: Option<u32>,
    cursor: Option<String>,
}

/// Conversations where the user wrote last and has had no answer for
/// `older_than_days` days: `MailboxView::Waiting`.
pub(super) fn list_waiting(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: ListWaitingArgs = parse(args)?;
    let days = a
        .older_than_days
        .unwrap_or(rumomail_core::query::WAITING_DEFAULT_DAYS);
    if days > MAX_WAITING_DAYS {
        return Err(ToolError::invalid(format!(
            "older_than_days must be between 0 and {MAX_WAITING_DAYS}"
        )));
    }
    let (scope, accounts) = resolve_scope(ctx, a.account.as_deref())?;
    let index = LabelIndex::load(ctx, &accounts)?;
    let limit = clamp_limit(a.limit, DEFAULT_THREADS, MAX_THREADS);
    let start = page_start(a.cursor.as_deref())?;
    let first_page = start == PageStart::Top;
    Ok(Plan {
        account: match scope {
            AccountScope::One(id) => Some(id),
            AccountScope::All => None,
        },
        audit: format!("older_than_days={days} limit={limit}"),
        confirm: None,
        run: Box::new(move |ctx| {
            let query = ThreadQuery::new(
                scope,
                MailboxView::Waiting {
                    older_than_days: days,
                },
            );
            let page = ctx
                .store
                .list_threads(&query, &PageRequest { start, limit })?;
            let mut out = Map::new();
            out.insert(
                "threads".into(),
                thread_rows(ctx, &accounts, &index, &page.threads),
            );
            out.insert("older_than_days".into(), json!(days));
            if let Some(next) = page.next {
                out.insert("next_cursor".into(), json!(Cursor::After(next).encode()));
            }
            if first_page && let Ok(total) = ctx.store.count_threads(&query) {
                out.insert("total".into(), json!(total));
            }
            Ok(Output::untrusted(Value::Object(out)))
        }),
    })
}

// ---------------------------------------------------------------------------
// list_contacts
// ---------------------------------------------------------------------------

const DEFAULT_CONTACTS: u32 = 50;
const MAX_CONTACTS: u32 = 200;

/// A correspondent's address as the store keys it: bare and lower-case.
fn contact_address(spec: &str) -> ToolResult<String> {
    let spec = single_line("contact", spec, 512)?;
    rumomail_core::model::Address::parse(&spec)
        .map(|a| a.email.trim().to_lowercase())
        .ok_or_else(|| {
            ToolError::invalid(format!(
                "contact: \"{}\" is not an e-mail address (see list_contacts)",
                super::truncate_chars(&spec, 80)
            ))
        })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListContactsArgs {
    account: Option<String>,
    query: Option<String>,
    order: Option<ContactOrder>,
    #[serde(default)]
    include_automated: bool,
    limit: Option<u32>,
    cursor: Option<String>,
}

pub(super) fn list_contacts(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: ListContactsArgs = parse(args)?;
    let (scope, _) = resolve_scope(ctx, a.account.as_deref())?;
    let filter = a
        .query
        .as_deref()
        .map(|q| single_line("query", q, 200))
        .transpose()?
        .unwrap_or_default();
    let limit = clamp_limit(a.limit, DEFAULT_CONTACTS, MAX_CONTACTS);
    let offset = u32::try_from(Cursor::offset(a.cursor.as_deref())?).map_err(|_| {
        ToolError::invalid("invalid cursor (use next_cursor from a previous result)")
    })?;
    let order = a.order.unwrap_or_default();
    let include_automated = a.include_automated;
    Ok(Plan {
        account: match scope {
            AccountScope::One(id) => Some(id),
            AccountScope::All => None,
        },
        // The filter may be a name or an address; it is not mail content.
        audit: format!(
            "query=\"{}\" limit={limit} offset={offset}",
            super::truncate_chars(&filter, 80)
        ),
        confirm: None,
        run: Box::new(move |ctx| {
            let accounts = ctx.store.list_accounts()?;
            // One more than asked for, to know whether there is a next page.
            let query = ContactQuery {
                scope,
                filter,
                order,
                include_automated,
                limit: limit + 1,
                offset,
                filter_by: Default::default(),
            };
            // The company is the user's CRM data: that order comes from the
            // people list (`sort_crm`); a store without the CRM falls back
            // to the plain list, where it is the name order.
            let mut contacts = if order == ContactOrder::Company {
                match ctx.store.list_crm(&query) {
                    Ok(entries) => entries.into_iter().map(|e| e.contact).collect(),
                    Err(_) => ctx.store.list_contacts(&query)?,
                }
            } else {
                ctx.store.list_contacts(&query)?
            };
            let share_crm = ctx.share_crm;
            let more = contacts.len() > limit as usize;
            contacts.truncate(limit as usize);
            let rows: Vec<Value> = contacts
                .iter()
                .map(|c| {
                    let mut m = Map::new();
                    m.insert("email".into(), json!(c.email));
                    put(
                        &mut m,
                        "name",
                        json!(
                            c.name
                                .as_deref()
                                .map(|n| super::truncate_chars(n.trim(), 200))
                        ),
                    );
                    m.insert("sent".into(), json!(c.sent_count));
                    m.insert("received".into(), json!(c.received_count));
                    m.insert("last_seen".into(), json!(iso(c.last_seen)));
                    m.insert(
                        "accounts".into(),
                        Value::Array(
                            c.accounts
                                .iter()
                                .map(|id| account_ref(&accounts, *id))
                                .collect(),
                        ),
                    );
                    put(&mut m, "automated", json!(c.is_automated()));
                    // The user's own notes about the person, in brief (a
                    // store without the CRM simply has none). Never in a
                    // run nobody asked for (`Ctx::share_crm`).
                    if share_crm
                        && let Some(meta) = ctx.store.get_contact_meta(&c.email).ok().flatten()
                    {
                        m.insert("crm".into(), crm_brief(&meta));
                    }
                    Value::Object(m)
                })
                .collect();
            let mut out = Map::new();
            let end = u64::from(offset) + rows.len() as u64;
            out.insert("contacts".into(), Value::Array(rows));
            if more {
                out.insert("next_cursor".into(), json!(Cursor::Offset(end).encode()));
            }
            // Display names are whatever the senders chose to call
            // themselves.
            Ok(Output::untrusted(Value::Object(out)))
        }),
    })
}

/// `{company, title, tags, has_notes}` of a CRM record, empty parts left
/// out.
fn crm_brief(meta: &ContactMeta) -> Value {
    let mut m = Map::new();
    put(&mut m, "company", json!(meta.company));
    put(&mut m, "title", json!(meta.title));
    put(&mut m, "tags", json!(meta.tags));
    put(&mut m, "has_notes", json!(!meta.notes.trim().is_empty()));
    Value::Object(m)
}

// ---------------------------------------------------------------------------
// get_contact
// ---------------------------------------------------------------------------

/// Notes longer than this are cut in `get_contact`.
const MAX_CONTACT_NOTES: usize = 2_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetContactArgs {
    email: String,
    account: Option<String>,
}

pub(super) fn get_contact(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: GetContactArgs = parse(args)?;
    let email = contact_address(&a.email)?;
    let (scope, _) = resolve_scope(ctx, a.account.as_deref())?;
    Ok(Plan {
        account: match scope {
            AccountScope::One(id) => Some(id),
            AccountScope::All => None,
        },
        // An address is not mail content.
        audit: format!("email={}", super::truncate_chars(&email, 120)),
        confirm: None,
        run: Box::new(move |ctx| {
            let accounts = ctx.store.list_accounts()?;
            let emails = ctx.store.contact_emails(&email)?;
            let primary = emails.first().cloned().unwrap_or_else(|| email.clone());
            let mut out = Map::new();
            out.insert("email".into(), json!(primary));
            put(
                &mut out,
                "aliases",
                json!(emails.get(1..).unwrap_or_default()),
            );
            if let Some(c) = ctx.store.get_contact(scope, &primary)? {
                put(
                    &mut out,
                    "name",
                    json!(
                        c.name
                            .as_deref()
                            .map(|n| super::truncate_chars(n.trim(), 200))
                    ),
                );
                out.insert(
                    "accounts".into(),
                    Value::Array(
                        c.accounts
                            .iter()
                            .map(|id| account_ref(&accounts, *id))
                            .collect(),
                    ),
                );
                put(&mut out, "automated", json!(c.is_automated()));
            }
            put(
                &mut out,
                "vip",
                json!(ctx.store.is_vip(&primary).unwrap_or(false)),
            );
            if let Some(meta) = ctx.store.get_contact_meta(&primary)? {
                let mut m = Map::new();
                put(&mut m, "display_name", json!(meta.display_name));
                put(&mut m, "company", json!(meta.company));
                put(&mut m, "title", json!(meta.title));
                put(&mut m, "phone", json!(meta.phone));
                put(&mut m, "website", json!(meta.website));
                put(&mut m, "tags", json!(meta.tags));
                put(
                    &mut m,
                    "notes",
                    json!(super::truncate_chars(&meta.notes, MAX_CONTACT_NOTES)),
                );
                if !meta.fields.is_empty() {
                    m.insert(
                        "fields".into(),
                        Value::Array(
                            meta.fields
                                .iter()
                                .map(|f| json!({"key": f.key, "value": f.value}))
                                .collect(),
                        ),
                    );
                }
                put(
                    &mut m,
                    "hidden_from_suggestions",
                    json!(meta.hide_from_suggestions),
                );
                out.insert("crm".into(), Value::Object(m));
            }
            let st = ctx.store.contact_stats(scope, &primary)?;
            let mut m = Map::new();
            m.insert("received".into(), json!(st.received_messages));
            m.insert("sent".into(), json!(st.sent_messages));
            m.insert("threads".into(), json!(st.threads));
            put(&mut m, "first_contact", json!(st.first_contact.map(iso)));
            put(&mut m, "last_received", json!(st.last_received.map(iso)));
            put(&mut m, "last_sent", json!(st.last_sent.map(iso)));
            put(
                &mut m,
                "their_typical_reply_secs",
                json!(st.their_reply_secs),
            );
            put(&mut m, "my_typical_reply_secs", json!(st.my_reply_secs));
            m.insert(
                "attachments_received".into(),
                json!(st.attachments_received),
            );
            m.insert("attachments_sent".into(), json!(st.attachments_sent));
            out.insert("stats".into(), Value::Object(m));
            // Names come from the senders; notes are the user's own.
            Ok(Output::untrusted(Value::Object(out)))
        }),
    })
}

// ---------------------------------------------------------------------------
// search_threads
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    query: String,
    account: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
    #[serde(default)]
    remote: bool,
}

pub(super) fn search_threads(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: SearchArgs = parse(args)?;
    let query = single_line("query", &a.query, 1000)?;
    if query.is_empty() {
        return Err(ToolError::invalid("query must not be empty"));
    }
    let (scope, accounts) = resolve_scope(ctx, a.account.as_deref())?;
    let index = LabelIndex::load(ctx, &accounts)?;
    let limit = clamp_limit(a.limit, DEFAULT_THREADS, MAX_THREADS);
    let account = match scope {
        AccountScope::One(id) => Some(id),
        AccountScope::All => None,
    };
    let audit = format!(
        "query=\"{}\" limit={limit}{}",
        super::truncate_chars(&query, 120),
        if a.remote { " remote" } else { "" }
    );
    if a.remote {
        let Some(account_id) = account else {
            return Err(ToolError::invalid(
                "a remote search needs \"account\" (it runs on Gmail's servers for one account)",
            ));
        };
        let token = match a.cursor.as_deref().map(Cursor::decode).transpose()? {
            None => None,
            Some(Cursor::Remote(t)) => Some(t),
            Some(_) => {
                return Err(ToolError::invalid(
                    "this cursor belongs to a local search (omit remote)",
                ));
            }
        };
        return Ok(Plan {
            account,
            audit,
            confirm: None,
            run: Box::new(move |ctx| {
                let (page, next) = ctx.service.search_remote(
                    account_id,
                    &query,
                    &PageRequest::top(limit),
                    token.as_deref(),
                )?;
                let mut out = Map::new();
                out.insert(
                    "threads".into(),
                    thread_rows(ctx, &accounts, &index, &page.threads),
                );
                if let Some(next) = next {
                    out.insert("next_cursor".into(), json!(Cursor::Remote(next).encode()));
                }
                Ok(Output::untrusted(Value::Object(out)))
            }),
        });
    }
    let start = page_start(a.cursor.as_deref())?;
    Ok(Plan {
        account,
        audit,
        confirm: None,
        run: Box::new(move |ctx| {
            let q = ThreadQuery::new(scope, MailboxView::Search(query));
            let page = ctx.store.list_threads(&q, &PageRequest { start, limit })?;
            let mut out = Map::new();
            out.insert(
                "threads".into(),
                thread_rows(ctx, &accounts, &index, &page.threads),
            );
            if let Some(next) = page.next {
                out.insert("next_cursor".into(), json!(Cursor::After(next).encode()));
            }
            Ok(Output::untrusted(Value::Object(out)))
        }),
    })
}

// ---------------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------------

/// Display text of a body: sanitised by the service, blank runs collapsed.
fn body_text(ctx: &Ctx, body: &MessageBody) -> String {
    let text = ctx.service.render_body(body).to_plain_text();
    let mut out = String::with_capacity(text.len());
    let mut blank = 0;
    for line in text.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            blank += 1;
            if blank > 1 {
                continue;
            }
        } else {
            blank = 0;
        }
        out.push_str(line);
        out.push('\n');
    }
    out.trim().to_owned()
}

struct BodyWindow {
    offset: usize,
    max_chars: usize,
}

fn message_json(
    ctx: &Ctx,
    index: &LabelIndex,
    message: &Message,
    body: Option<&MessageBody>,
    codes: &[OneTimeCode],
    window: Option<&BodyWindow>,
) -> Value {
    let mut m = Map::new();
    m.insert("message_id".into(), json!(message.id));
    m.insert("thread_id".into(), json!(message.thread_id));
    m.insert("from".into(), json!(address(&message.from)));
    put(&mut m, "to", addresses(&message.to));
    put(&mut m, "cc", addresses(&message.cc));
    put(&mut m, "bcc", addresses(&message.bcc));
    put(&mut m, "reply_to", addresses(&message.reply_to));
    m.insert("date".into(), json!(iso(message.date)));
    m.insert("subject".into(), json!(hide(&message.subject, codes)));
    put(&mut m, "unread", json!(message.is_unread()));
    put(&mut m, "starred", json!(message.is_starred()));
    put(&mut m, "draft", json!(message.is_draft()));
    put(
        &mut m,
        "labels",
        label_names(index, message.account_id, &message.label_ids),
    );
    let attachments: Vec<Value> = message
        .attachments
        .iter()
        .map(|a| {
            let mut o = Map::new();
            o.insert("part_id".into(), json!(a.part_id));
            o.insert("filename".into(), json!(a.filename));
            o.insert("mime_type".into(), json!(a.mime_type));
            o.insert("size".into(), json!(a.size));
            put(&mut o, "inline", json!(a.inline));
            Value::Object(o)
        })
        .collect();
    put(&mut m, "attachments", Value::Array(attachments));
    // That the unsubscribe tool can act on this message, and how; the
    // sender's link itself is not handed out.
    put(
        &mut m,
        "unsubscribe",
        json!(
            message
                .unsubscribe
                .as_ref()
                .and_then(|info| info.method())
                .map(|method| super::rules::method_name(&method))
        ),
    );
    match (window, body) {
        (Some(window), Some(body)) => {
            let text = hide(&body_text(ctx, body), codes);
            let total = text.chars().count();
            let shown: String = text
                .chars()
                .skip(window.offset)
                .take(window.max_chars)
                .collect();
            let end = window.offset + shown.chars().count();
            m.insert("body".into(), json!(shown));
            if window.offset > 0 {
                m.insert("body_offset".into(), json!(window.offset));
            }
            if end < total {
                m.insert("truncated".into(), json!(true));
                m.insert("body_total_chars".into(), json!(total));
                m.insert("next_body_offset".into(), json!(end));
            }
        }
        (Some(_), None) => {
            put(&mut m, "snippet", json!(hide(&message.snippet, codes)));
            m.insert("body_missing".into(), json!(true));
        }
        (None, _) => put(&mut m, "snippet", json!(hide(&message.snippet, codes))),
    }
    put(&mut m, "one_time_code_hidden", json!(!codes.is_empty()));
    Value::Object(m)
}

// ---------------------------------------------------------------------------
// get_thread
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetThreadArgs {
    account: Option<String>,
    thread_id: String,
    limit: Option<u32>,
    cursor: Option<String>,
    max_body_chars: Option<u32>,
    include_bodies: Option<bool>,
}

pub(super) fn get_thread(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: GetThreadArgs = parse(args)?;
    let account = resolve_account(ctx, a.account.as_deref())?;
    let thread_id = single_line("thread_id", &a.thread_id, 256)?;
    if thread_id.is_empty() {
        return Err(ToolError::invalid("thread_id must not be empty"));
    }
    let limit = clamp_limit(a.limit, DEFAULT_MESSAGES, MAX_MESSAGES) as usize;
    let offset = Cursor::offset(a.cursor.as_deref())? as usize;
    let window = a.include_bodies.unwrap_or(true).then(|| BodyWindow {
        offset: 0,
        max_chars: a
            .max_body_chars
            .unwrap_or(DEFAULT_BODY_CHARS)
            .clamp(1, MAX_BODY_CHARS) as usize,
    });
    Ok(Plan {
        account: Some(account.id),
        audit: format!("thread={thread_id}"),
        confirm: None,
        run: Box::new(move |ctx| {
            let key = ThreadKey::new(account.id, ThreadId::new(thread_id));
            let detail = load_thread(ctx, &key, window.is_some())?;
            let accounts = [account];
            let index = LabelIndex::load(ctx, &accounts)?;
            let codes = ctx.redactor.scan_thread(ctx.service.as_ref(), &detail);
            let total = detail.messages.len();
            let messages: Vec<Value> = detail
                .messages
                .iter()
                .skip(offset)
                .take(limit)
                .map(|m| {
                    message_json(
                        ctx,
                        &index,
                        &m.message,
                        m.body.as_ref(),
                        &codes,
                        window.as_ref(),
                    )
                })
                .collect();
            let end = offset + messages.len();
            let mut out = Map::new();
            out.insert(
                "thread".into(),
                thread_row(&accounts, &index, &detail.summary, &codes),
            );
            out.insert("messages".into(), Value::Array(messages));
            if end < total {
                out.insert(
                    "next_cursor".into(),
                    json!(Cursor::Offset(end as u64).encode()),
                );
            }
            Ok(Output::untrusted(Value::Object(out)))
        }),
    })
}

/// With bodies: through the service (fetches missing bodies). Without: the
/// cache is enough.
fn load_thread(ctx: &Ctx, key: &ThreadKey, bodies: bool) -> ToolResult<ThreadDetail> {
    let unknown = || {
        ToolError::invalid(format!(
            "unknown thread \"{}\" in this account",
            key.thread_id
        ))
    };
    if bodies {
        match ctx.service.load_thread(key) {
            Ok(detail) => Ok(detail),
            Err(rumomail_core::Error::NotFound(_)) => Err(unknown()),
            Err(e) => Err(e.into()),
        }
    } else {
        ctx.store.get_thread(key)?.ok_or_else(unknown)
    }
}

// ---------------------------------------------------------------------------
// get_message
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetMessageArgs {
    account: Option<String>,
    message_id: String,
    max_body_chars: Option<u32>,
    body_offset: Option<u32>,
}

fn find_message(ctx: &Ctx, account: AccountId, id: &str) -> ToolResult<Message> {
    let id = single_line("message_id", id, 256)?;
    ctx.store
        .get_message(account, &MessageId::new(id.clone()))?
        .ok_or_else(|| ToolError::invalid(format!("unknown message \"{id}\" in this account")))
}

pub(super) fn get_message(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: GetMessageArgs = parse(args)?;
    let account = resolve_account(ctx, a.account.as_deref())?;
    let message = find_message(ctx, account.id, &a.message_id)?;
    let window = BodyWindow {
        offset: a.body_offset.unwrap_or(0) as usize,
        max_chars: a
            .max_body_chars
            .unwrap_or(DEFAULT_BODY_CHARS)
            .clamp(1, MAX_BODY_CHARS) as usize,
    };
    Ok(Plan {
        account: Some(account.id),
        audit: format!("message={}", message.id),
        confirm: None,
        run: Box::new(move |ctx| {
            let key = ThreadKey::new(account.id, message.thread_id.clone());
            // Loading the thread fetches a missing body; offline we fall
            // back to whatever the cache has.
            let detail = match ctx.service.load_thread(&key) {
                Ok(d) => Some(d),
                Err(_) => ctx.store.get_thread(&key)?,
            };
            let body = match detail
                .as_ref()
                .and_then(|d| d.messages.iter().find(|m| m.message.id == message.id))
                .and_then(|m| m.body.clone())
            {
                Some(b) => Some(b),
                None => ctx.store.get_body(account.id, &message.id)?,
            };
            let mut codes = detail
                .as_ref()
                .map(|d| ctx.redactor.scan_thread(ctx.service.as_ref(), d))
                .unwrap_or_default();
            if detail.is_none() {
                let rendered = body
                    .as_ref()
                    .map(|b| ctx.service.render_body(b).to_plain_text());
                let plain = body.as_ref().and_then(|b| b.plain.as_deref());
                codes.extend(
                    ctx.redactor
                        .scan_message(&message, plain, rendered.as_deref()),
                );
            }
            let index = LabelIndex::load(ctx, std::slice::from_ref(&account))?;
            let mut value =
                message_json(ctx, &index, &message, body.as_ref(), &codes, Some(&window));
            if let Value::Object(m) = &mut value {
                m.insert("account".into(), json!(account.email));
            }
            Ok(Output::untrusted(json!({ "message": value })))
        }),
    })
}

// ---------------------------------------------------------------------------
// get_attachment
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetAttachmentArgs {
    account: Option<String>,
    message_id: String,
    part_id: String,
    #[serde(default)]
    include_content: bool,
    max_bytes: Option<u64>,
}

fn is_text_mime(mime: &str) -> bool {
    let mime = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    mime.starts_with("text/")
        || matches!(
            mime.as_str(),
            "application/json"
                | "application/xml"
                | "application/csv"
                | "application/x-ndjson"
                | "application/yaml"
                | "application/x-yaml"
                | "application/toml"
                | "message/rfc822"
        )
        || mime.ends_with("+json")
        || mime.ends_with("+xml")
}

pub(super) fn get_attachment(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: GetAttachmentArgs = parse(args)?;
    let account = resolve_account(ctx, a.account.as_deref())?;
    let message = find_message(ctx, account.id, &a.message_id)?;
    let part = a.part_id.trim().to_owned();
    let attachment = message
        .attachments
        .iter()
        .find(|x| x.part_id == part || x.id.as_str() == part)
        .or_else(|| message.attachments.iter().find(|x| x.filename == part))
        .cloned()
        .ok_or_else(|| {
            ToolError::invalid(format!(
                "message {} has no attachment \"{}\" (see the attachments list of get_message)",
                message.id,
                super::truncate_chars(&part, 80)
            ))
        })?;
    let cap = a
        .max_bytes
        .unwrap_or(u64::MAX)
        .min(ctx.cfg.max_attachment_bytes);
    Ok(Plan {
        account: Some(account.id),
        audit: format!(
            "message={} part={} content={}",
            message.id, attachment.part_id, a.include_content
        ),
        confirm: None,
        run: Box::new(move |ctx| {
            let mut m = Map::new();
            m.insert("message_id".into(), json!(message.id));
            m.insert("part_id".into(), json!(attachment.part_id));
            m.insert("filename".into(), json!(attachment.filename));
            m.insert("mime_type".into(), json!(attachment.mime_type));
            m.insert("size".into(), json!(attachment.size));
            put(&mut m, "inline", json!(attachment.inline));
            if a.include_content {
                if cap == 0 {
                    return Err(ToolError::Failed(
                        "attachment content is disabled (max_attachment_bytes is 0)".into(),
                    ));
                }
                let path = ctx.service.fetch_attachment(
                    account.id,
                    &message.id,
                    &attachment.part_id,
                    &CancelToken::new(),
                )?;
                // Never read more than the cap (+1 byte to notice that there
                // is more).
                let mut bytes = Vec::new();
                std::fs::File::open(&path)
                    .and_then(|f| f.take(cap.saturating_add(1)).read_to_end(&mut bytes))
                    .map_err(|e| {
                        ToolError::Failed(format!("could not read the attachment: {}", e.kind()))
                    })?;
                let truncated = bytes.len() as u64 > cap;
                bytes.truncate(cap as usize);
                m.insert("returned_bytes".into(), json!(bytes.len()));
                put(&mut m, "truncated", json!(truncated));
                if is_text_mime(&attachment.mime_type) {
                    m.insert("text".into(), json!(String::from_utf8_lossy(&bytes)));
                } else {
                    use base64::Engine;
                    m.insert(
                        "base64".into(),
                        json!(base64::engine::general_purpose::STANDARD.encode(&bytes)),
                    );
                }
            }
            Ok(Output::untrusted(json!({ "attachment": m })))
        }),
    })
}

// ---------------------------------------------------------------------------
// sync_now
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SyncArgs {
    account: Option<String>,
}

pub(super) fn sync_now(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: SyncArgs = parse(args)?;
    let (scope, accounts) = resolve_scope(ctx, a.account.as_deref())?;
    let account = match scope {
        AccountScope::One(id) => Some(id),
        AccountScope::All => None,
    };
    Ok(Plan {
        account,
        audit: String::new(),
        confirm: None,
        run: Box::new(move |ctx| {
            ctx.service.sync_now(account);
            let rows: Vec<Value> = accounts
                .iter()
                .map(|acc| {
                    let status = ctx.service.sync_status(acc.id);
                    let mut m = Map::new();
                    m.insert("account".into(), json!(acc.email));
                    m.insert("sync".into(), json!(status.phase));
                    put(&mut m, "pending_changes", json!(status.pending_mutations));
                    put(&mut m, "error", json!(status.error));
                    Value::Object(m)
                })
                .collect();
            Ok(Output::trusted(json!({
                "status": "sync_requested",
                "accounts": rows,
            })))
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_mime_types() {
        for t in [
            "text/plain",
            "TEXT/CSV; charset=utf-8",
            "application/json",
            "application/ld+json",
            "image/svg+xml",
        ] {
            assert!(is_text_mime(t), "{t}");
        }
        for t in ["application/pdf", "image/png", "application/zip", ""] {
            assert!(!is_text_mime(t), "{t}");
        }
    }
}
