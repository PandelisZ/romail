//! Write and guarded tools. Every change goes through `MailService`
//! (`apply`, `save_draft`, `send_draft`, the label methods), never the store,
//! so the outbox, the undo-send window, events and the optimistic UI behave
//! exactly as for an action taken in the app.

use super::{
    Confirm, Ctx, LabelIndex, MAX_RECIPIENTS, MAX_SUBJECT_CHARS, OneOrMany, Output, Plan,
    ToolError, ToolResult, address, addresses, check_body, detail, find_draft, find_shared, iso,
    parse, parse_addresses, parse_time, put, require_feature, resolve_account, resolve_threads,
    shared_labels, single_line, system_label_id, truncate_chars,
};
use crate::redact::hide;
use rumomail_core::account::Feature;
use rumomail_core::backend::LabelSpec;
use rumomail_core::identity::reply_identity;
use rumomail_core::ids::{AccountId, LabelId, MessageId, SharedLabelId, ThreadKey};
use rumomail_core::labels::{label_descendants, validate_label_name};
use rumomail_core::model::{
    Account, Address, ComposeMode, Draft, LabelColor, LabelKind, Message, ThreadSummary,
    reply_recipients, reply_subject, system_labels,
};
use rumomail_core::mutation::{LabelDelta, MailAction};
use rumomail_core::otp::OneTimeCode;
use rumomail_core::query::AccountScope;
use rumomail_core::service::ColorTarget;
use rumomail_core::shared::{SharedLabel, SharedLabelSpec};
use serde::Deserialize;
use serde_json::{Map, Value, json};

fn keys(threads: &[ThreadSummary]) -> Vec<ThreadKey> {
    threads.iter().map(|t| t.key.clone()).collect()
}

pub(super) fn address_list(list: &[Address]) -> String {
    list.iter().map(address).collect::<Vec<_>>().join(", ")
}

pub(super) fn emails(list: &[Address]) -> String {
    list.iter()
        .map(|a| a.email.as_str())
        .collect::<Vec<_>>()
        .join(",")
}

// ---------------------------------------------------------------------------
// Drafts
// ---------------------------------------------------------------------------

/// One-time codes in the conversation a draft answers. A reply's subject is
/// taken from the mail it answers, so whatever echoes a draft back to the
/// client (or into the audit trail) hides these first.
pub(super) fn draft_codes(ctx: &Ctx, draft: &Draft) -> Vec<OneTimeCode> {
    let Some(thread_id) = &draft.thread_id else {
        return Vec::new();
    };
    let key = ThreadKey::new(draft.account_id, thread_id.clone());
    match ctx.store.get_thread(&key) {
        Ok(Some(detail)) => ctx.redactor.scan_thread(ctx.service.as_ref(), &detail),
        _ => Vec::new(),
    }
}

fn draft_json(account: &Account, d: &Draft, codes: &[OneTimeCode]) -> Value {
    let mut m = Map::new();
    m.insert("draft_id".into(), json!(d.id));
    m.insert("account".into(), json!(account.email));
    put(&mut m, "to", addresses(&d.to));
    put(&mut m, "cc", addresses(&d.cc));
    put(&mut m, "bcc", addresses(&d.bcc));
    m.insert("subject".into(), json!(hide(&d.subject, codes)));
    put(&mut m, "one_time_code_hidden", json!(!codes.is_empty()));
    put(&mut m, "thread_id", json!(d.thread_id));
    put(
        &mut m,
        "in_reply_to_message_id",
        json!(d.in_reply_to_message),
    );
    m.insert("body_chars".into(), json!(d.body.chars().count()));
    put(&mut m, "has_quoted_original", json!(d.quoted.is_some()));
    Value::Object(m)
}

/// The agent's text followed by whatever the service pre-filled (the
/// account's signature).
fn with_signature(text: &str, prefilled: &str) -> String {
    if prefilled.trim().is_empty() {
        text.to_owned()
    } else {
        format!("{}\n\n{}", text.trim_end(), prefilled.trim_start())
    }
}

fn check_recipient_count(to: &[Address], cc: &[Address], bcc: &[Address]) -> ToolResult<()> {
    if to.len() + cc.len() + bcc.len() > MAX_RECIPIENTS {
        return Err(ToolError::invalid(format!(
            "too many recipients (max {MAX_RECIPIENTS})"
        )));
    }
    Ok(())
}

fn find_message(ctx: &Ctx, account: AccountId, id: &str) -> ToolResult<Message> {
    let id = single_line("message id", id, 256)?;
    ctx.store
        .get_message(account, &MessageId::new(id.clone()))?
        .ok_or_else(|| ToolError::invalid(format!("unknown message \"{id}\" in this account")))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateDraftArgs {
    account: Option<String>,
    #[serde(default)]
    to: OneOrMany,
    #[serde(default)]
    cc: OneOrMany,
    #[serde(default)]
    bcc: OneOrMany,
    subject: Option<String>,
    body: String,
    reply_to_message_id: Option<String>,
    #[serde(default)]
    reply_all: bool,
}

pub(super) fn create_draft(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: CreateDraftArgs = parse(args)?;
    let account = resolve_account(ctx, a.account.as_deref())?;
    let to = parse_addresses("to", &a.to.into_vec())?;
    let cc = parse_addresses("cc", &a.cc.into_vec())?;
    let bcc = parse_addresses("bcc", &a.bcc.into_vec())?;
    check_recipient_count(&to, &cc, &bcc)?;
    let subject = a
        .subject
        .as_deref()
        .map(|s| single_line("subject", s, MAX_SUBJECT_CHARS))
        .transpose()?;
    check_body(&a.body)?;
    let original = a
        .reply_to_message_id
        .as_deref()
        .map(|id| find_message(ctx, account.id, id))
        .transpose()?;
    let body = a.body;
    let reply_all = a.reply_all;
    Ok(Plan {
        account: Some(account.id),
        audit: format!(
            "to={}{}",
            emails(&to),
            original
                .as_ref()
                .map(|m| format!(" reply_to={}", m.id))
                .unwrap_or_default()
        ),
        confirm: None,
        run: Box::new(move |ctx| {
            let mut draft = match &original {
                Some(message) => {
                    let key = ThreadKey::new(account.id, message.thread_id.clone());
                    // Best effort: makes the body available for the quote.
                    let _ = ctx.service.load_thread(&key);
                    let mode = if reply_all {
                        ComposeMode::ReplyAll
                    } else {
                        ComposeMode::Reply
                    };
                    ctx.service.new_reply(&key, &message.id, mode)?
                }
                None => ctx.service.new_draft(account.id)?,
            };
            draft.body = with_signature(&body, &draft.body);
            if !to.is_empty() {
                draft.to = to;
            }
            if !cc.is_empty() {
                draft.cc = cc;
            }
            if !bcc.is_empty() {
                draft.bcc = bcc;
            }
            if let Some(subject) = subject {
                draft.subject = subject;
            }
            ctx.service.save_draft(&draft)?;
            ctx.drafts.remember(&draft);
            ctx.journal.created_draft(&draft);
            let codes = draft_codes(ctx, &draft);
            let value =
                json!({ "status": "draft_saved", "draft": draft_json(&account, &draft, &codes) });
            // A reply's subject and recipients come from the original mail.
            Ok(if original.is_some() {
                Output::untrusted(value)
            } else {
                Output::trusted(value)
            })
        }),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateDraftArgs {
    account: Option<String>,
    draft_id: String,
    to: Option<OneOrMany>,
    cc: Option<OneOrMany>,
    bcc: Option<OneOrMany>,
    subject: Option<String>,
    body: Option<String>,
}

pub(super) fn update_draft(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: UpdateDraftArgs = parse(args)?;
    let account = resolve_account(ctx, a.account.as_deref())?;
    let mut draft = find_draft(ctx, account.id, &a.draft_id)?;
    if a.to.is_none()
        && a.cc.is_none()
        && a.bcc.is_none()
        && a.subject.is_none()
        && a.body.is_none()
    {
        return Err(ToolError::invalid(
            "nothing to update: pass at least one of to, cc, bcc, subject, body",
        ));
    }
    if let Some(to) = a.to {
        draft.to = parse_addresses("to", &to.into_vec())?;
    }
    if let Some(cc) = a.cc {
        draft.cc = parse_addresses("cc", &cc.into_vec())?;
    }
    if let Some(bcc) = a.bcc {
        draft.bcc = parse_addresses("bcc", &bcc.into_vec())?;
    }
    check_recipient_count(&draft.to, &draft.cc, &draft.bcc)?;
    if let Some(subject) = a.subject.as_deref() {
        draft.subject = single_line("subject", subject, MAX_SUBJECT_CHARS)?;
    }
    if let Some(body) = a.body {
        check_body(&body)?;
        draft.body = body;
    }
    Ok(Plan {
        account: Some(account.id),
        audit: format!("draft={}", draft.id),
        confirm: None,
        run: Box::new(move |ctx| {
            ctx.service.save_draft(&draft)?;
            let codes = draft_codes(ctx, &draft);
            let value = json!({
                "status": "draft_saved",
                "draft": draft_json(&account, &draft, &codes),
            });
            // A reply draft's subject and recipients come from mail.
            Ok(if draft.thread_id.is_some() {
                Output::untrusted(value)
            } else {
                Output::trusted(value)
            })
        }),
    })
}

// ---------------------------------------------------------------------------
// Sending (guarded)
// ---------------------------------------------------------------------------

pub(super) struct Outgoing<'a> {
    pub from: &'a Account,
    /// The identity it is sent as, when known (an alias of `from`).
    pub sender: Option<&'a Address>,
    pub to: &'a [Address],
    pub cc: &'a [Address],
    pub bcc: &'a [Address],
    pub subject: &'a str,
    pub body: &'a str,
}

pub(super) fn send_confirmation(
    o: &Outgoing<'_>,
    extra: Vec<(&str, String)>,
    binding: Value,
) -> Confirm {
    let recipients: Vec<&Address> = o.to.iter().chain(o.cc).chain(o.bcc).collect();
    let first = recipients.first().map_or("", |a| a.email.as_str());
    let others = recipients.len().saturating_sub(1);
    let summary = format!(
        "Send \"{}\" to {first}{}",
        truncate_chars(o.subject, 80),
        match others {
            0 => String::new(),
            n => format!(" and {n} more"),
        }
    );
    let mut details = vec![
        detail(
            "From",
            match o.sender {
                Some(sender) if !sender.email.eq_ignore_ascii_case(&o.from.email) => {
                    format!("{} (sent through {})", sender.email, o.from.email)
                }
                _ => o.from.email.clone(),
            },
        ),
        detail("To", address_list(o.to)),
    ];
    if !o.cc.is_empty() {
        details.push(detail("Cc", address_list(o.cc)));
    }
    if !o.bcc.is_empty() {
        details.push(detail("Bcc", address_list(o.bcc)));
    }
    details.push(detail("Subject", o.subject));
    for (label, value) in extra {
        details.push(detail(label, value));
    }
    // The whole body, untruncated: the user must be able to read exactly
    // what would leave.
    details.push(detail("Body", o.body));
    Confirm {
        summary,
        details,
        binding,
    }
}

/// The service appends the account's own signature to new messages; say so
/// rather than let the confirmation claim the body is complete without it.
fn signature_note(account: &Account) -> Vec<(&'static str, String)> {
    if account.signature.trim().is_empty() {
        Vec::new()
    } else {
        vec![(
            "Signature",
            "the account's signature is appended below the body".to_owned(),
        )]
    }
}

/// `subject` must already have one-time codes hidden (see [`draft_codes`]):
/// the audit trail never holds one.
pub(super) fn send_audit(to: &[Address], cc: &[Address], bcc: &[Address], subject: &str) -> String {
    let all: Vec<Address> = to.iter().chain(cc).chain(bcc).cloned().collect();
    format!(
        "to={} subject=\"{}\"",
        emails(&all),
        truncate_chars(subject, 100)
    )
}

fn queued(
    ctx: &Ctx,
    account: &Account,
    draft: &Draft,
    sends_at: rumomail_core::Timestamp,
) -> Output {
    let codes = draft_codes(ctx, draft);
    let value = json!({
        "status": "queued",
        "account": account.email,
        "draft_id": draft.id,
        "to": addresses(&draft.to),
        "subject": hide(&draft.subject, &codes),
        "sends_at": iso(sends_at),
        "note": "Queued in RumoMail's outbox. The user can still undo the send in RumoMail until sends_at.",
    });
    // A reply's subject and recipients come from the mail it answers.
    if draft.thread_id.is_some() {
        Output::untrusted(value)
    } else {
        Output::trusted(value)
    }
}

pub(super) fn require_recipients(
    to: &[Address],
    cc: &[Address],
    bcc: &[Address],
) -> ToolResult<()> {
    if to.is_empty() && cc.is_empty() && bcc.is_empty() {
        return Err(ToolError::invalid("at least one recipient is required"));
    }
    check_recipient_count(to, cc, bcc)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendDraftArgs {
    account: Option<String>,
    draft_id: String,
}

pub(super) fn send_draft(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: SendDraftArgs = parse(args)?;
    let account = resolve_account(ctx, a.account.as_deref())?;
    let draft = find_draft(ctx, account.id, &a.draft_id)?;
    require_recipients(&draft.to, &draft.cc, &draft.bcc)?;
    let confirm = draft_confirmation(&account, &draft, Vec::new(), Value::Null);
    Ok(Plan {
        account: Some(account.id),
        audit: draft_audit(ctx, &draft),
        confirm: Some(confirm),
        // Sends the draft as it was read above (the service saves what it is
        // given), not whatever the store holds by then.
        run: Box::new(move |ctx| {
            let receipt = ctx.service.send_draft(&draft)?;
            Ok(queued(ctx, &account, &draft, receipt.sends_at))
        }),
    })
}

/// `draft=<id> to=... subject="..."` for the audit trail.
pub(super) fn draft_audit(ctx: &Ctx, draft: &Draft) -> String {
    let codes = draft_codes(ctx, draft);
    format!(
        "draft={} {}",
        draft.id,
        send_audit(
            &draft.to,
            &draft.cc,
            &draft.bcc,
            &hide(&draft.subject, &codes)
        )
    )
}

/// What the user approves when an existing draft is to leave (now, later,
/// or again after a failure): everything that would be sent. The approval
/// is bound to this exact content plus `also_bound`: if the draft is edited
/// before the user answers, the fingerprint changes and the approval is
/// void.
pub(super) fn draft_confirmation(
    account: &Account,
    draft: &Draft,
    mut extra: Vec<(&str, String)>,
    also_bound: Value,
) -> Confirm {
    let text = draft.full_text();
    let attachments: Vec<String> = draft
        .attachments
        .iter()
        .map(|x| format!("{} ({} bytes)", x.filename, x.size))
        .collect();
    if !attachments.is_empty() {
        extra.push(("Attachments", attachments.join(", ")));
    }
    let binding = json!({
        "draft": draft.id,
        "to": addresses(&draft.to),
        "cc": addresses(&draft.cc),
        "bcc": addresses(&draft.bcc),
        "subject": draft.subject,
        "body": text,
        "attachments": attachments,
        "also": also_bound,
    });
    send_confirmation(
        &Outgoing {
            from: account,
            sender: draft.from.as_ref(),
            to: &draft.to,
            cc: &draft.cc,
            bcc: &draft.bcc,
            subject: &draft.subject,
            body: &text,
        },
        extra,
        binding,
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendMessageArgs {
    account: Option<String>,
    /// One of the account's sender identities (see list_accounts).
    #[serde(default)]
    from: Option<String>,
    to: OneOrMany,
    #[serde(default)]
    cc: OneOrMany,
    #[serde(default)]
    bcc: OneOrMany,
    subject: String,
    body: String,
}

/// Queue the send; a draft that fails validation is not left behind.
fn send_new(ctx: &Ctx, account: &Account, draft: Draft) -> ToolResult<Output> {
    match ctx.service.send_draft(&draft) {
        Ok(receipt) => Ok(queued(ctx, account, &draft, receipt.sends_at)),
        Err(e) => {
            let _ = ctx.service.discard_draft(account.id, &draft.id);
            Err(e.into())
        }
    }
}

pub(super) fn send_message(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: SendMessageArgs = parse(args)?;
    let account = resolve_account(ctx, a.account.as_deref())?;
    let to = parse_addresses("to", &a.to.into_vec())?;
    let cc = parse_addresses("cc", &a.cc.into_vec())?;
    let bcc = parse_addresses("bcc", &a.bcc.into_vec())?;
    require_recipients(&to, &cc, &bcc)?;
    let subject = single_line("subject", &a.subject, MAX_SUBJECT_CHARS)?;
    check_body(&a.body)?;
    if a.body.trim().is_empty() && subject.is_empty() {
        return Err(ToolError::invalid("subject and body are both empty"));
    }
    let body = a.body;
    let identity = match a.from.as_deref().map(str::trim).filter(|f| !f.is_empty()) {
        None => None,
        Some(wanted) => {
            let identities = ctx.store.list_identities(AccountScope::One(account.id))?;
            let found = identities
                .into_iter()
                .find(|i| i.email.eq_ignore_ascii_case(wanted))
                .ok_or_else(|| {
                    ToolError::invalid(format!(
                        "\"{wanted}\" is not one of the addresses {} can send as (see list_accounts)",
                        account.email
                    ))
                })?;
            Some(found)
        }
    };
    let sender = identity.as_ref().map(|i| i.from_address(Some(&account)));
    let confirm = send_confirmation(
        &Outgoing {
            from: &account,
            sender: sender.as_ref(),
            to: &to,
            cc: &cc,
            bcc: &bcc,
            subject: &subject,
            body: &body,
        },
        signature_note(&account),
        Value::Null,
    );
    Ok(Plan {
        account: Some(account.id),
        audit: send_audit(&to, &cc, &bcc, &subject),
        confirm: Some(confirm),
        run: Box::new(move |ctx| {
            let mut draft = ctx.service.new_draft(account.id)?;
            if let Some(identity) = &identity {
                draft.set_identity(
                    Some(identity.from_address(Some(&account))),
                    identity.reply_to_address(),
                );
            }
            draft.body = with_signature(&body, &draft.body);
            draft.to = to;
            draft.cc = cc;
            draft.bcc = bcc;
            draft.subject = subject;
            send_new(ctx, &account, draft)
        }),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplyArgs {
    account: Option<String>,
    message_id: String,
    body: String,
    #[serde(default)]
    reply_all: bool,
}

pub(super) fn reply(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: ReplyArgs = parse(args)?;
    let account = resolve_account(ctx, a.account.as_deref())?;
    let original = find_message(ctx, account.id, &a.message_id)?;
    check_body(&a.body)?;
    if a.body.trim().is_empty() {
        return Err(ToolError::invalid("body must not be empty"));
    }
    // Recipients and subject are computed here, shown to the user, and then
    // forced onto the outgoing draft: what is approved is what is sent.
    // Every one of the user's addresses is left out of reply-all, and the
    // reply is sent as the identity the original was addressed to (as the
    // app does); both are shown in the confirmation.
    let me = ctx.store.me()?;
    let (to, cc) = reply_recipients(&original, &me, a.reply_all);
    let identities = ctx.store.list_identities(AccountScope::All)?;
    let sender = reply_identity(&identities, account.id, &original).map(|identity| {
        let owner = ctx.store.get_account(identity.account_id).ok().flatten();
        (identity.account_id, identity.from_address(owner.as_ref()))
    });
    let sending_account = match &sender {
        Some((id, _)) if *id != account.id => ctx
            .store
            .get_account(*id)?
            .unwrap_or_else(|| account.clone()),
        _ => account.clone(),
    };
    require_recipients(&to, &cc, &[])?;
    let subject = single_line(
        "subject",
        &reply_subject(&original.subject)
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect::<String>(),
        MAX_SUBJECT_CHARS,
    )?;
    let body = a.body;
    let reply_all = a.reply_all;
    let audit_subject = {
        let key = ThreadKey::new(account.id, original.thread_id.clone());
        let codes = match ctx.store.get_thread(&key) {
            Ok(Some(detail)) => ctx.redactor.scan_thread(ctx.service.as_ref(), &detail),
            _ => Vec::new(),
        };
        hide(&subject, &codes)
    };
    let confirm = send_confirmation(
        &Outgoing {
            from: &sending_account,
            sender: sender.as_ref().map(|(_, address)| address),
            to: &to,
            cc: &cc,
            bcc: &[],
            subject: &subject,
            body: &body,
        },
        vec![(
            "In reply to",
            format!(
                "message from {} of {} (the original is quoted below the reply)",
                address(&original.from),
                iso(original.date)
            ),
        )],
        Value::Null,
    );
    Ok(Plan {
        account: Some(account.id),
        audit: format!(
            "message={} {}",
            original.id,
            send_audit(&to, &cc, &[], &audit_subject)
        ),
        confirm: Some(confirm),
        run: Box::new(move |ctx| {
            let key = ThreadKey::new(account.id, original.thread_id.clone());
            let _ = ctx.service.load_thread(&key);
            let mode = if reply_all {
                ComposeMode::ReplyAll
            } else {
                ComposeMode::Reply
            };
            let mut draft = ctx.service.new_reply(&key, &original.id, mode)?;
            // What was approved is what is sent: the same account and From.
            if draft.account_id != sending_account.id {
                let _ = ctx.service.discard_draft(draft.account_id, &draft.id);
                return Err(ToolError::invalid(
                    "the sender identities changed while the reply was being approved; try again",
                ));
            }
            if let Some((_, address)) = &sender
                && draft
                    .from
                    .as_ref()
                    .is_none_or(|from| !from.email.eq_ignore_ascii_case(&address.email))
            {
                draft.from = Some(address.clone());
            }
            draft.body = with_signature(&body, &draft.body);
            draft.to = to;
            draft.cc = cc;
            draft.bcc = Vec::new();
            draft.subject = subject;
            send_new(ctx, &sending_account, draft)
        }),
    })
}

// ---------------------------------------------------------------------------
// Thread actions
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ThreadsArgs {
    account: Option<String>,
    thread_ids: OneOrMany,
}

pub(super) enum Simple {
    Archive,
    Read(bool),
}

fn applied(ctx: &Ctx, action: &MailAction) -> ToolResult<Output> {
    let receipt = ctx.apply(action)?;
    Ok(Output::trusted(json!({
        "status": "ok",
        "result": receipt.description,
        "threads": action.threads().len(),
        "changed": receipt.affected,
    })))
}

pub(super) fn simple_action(ctx: &Ctx, args: Value, kind: Simple) -> ToolResult<Plan> {
    let a: ThreadsArgs = parse(args)?;
    let account = resolve_account(ctx, a.account.as_deref())?;
    let threads = keys(&resolve_threads(ctx, account.id, &a.thread_ids.into_vec())?);
    let action = match kind {
        Simple::Archive => MailAction::Archive { threads },
        Simple::Read(read) => MailAction::SetRead { threads, read },
    };
    Ok(Plan {
        account: Some(account.id),
        audit: format!("threads={}", action.threads().len()),
        confirm: None,
        run: Box::new(move |ctx| applied(ctx, &action)),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StarArgs {
    account: Option<String>,
    thread_ids: OneOrMany,
    starred: Option<bool>,
}

pub(super) fn star(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: StarArgs = parse(args)?;
    let account = resolve_account(ctx, a.account.as_deref())?;
    let threads = keys(&resolve_threads(ctx, account.id, &a.thread_ids.into_vec())?);
    let starred = a.starred.unwrap_or(true);
    let action = MailAction::SetStarred { threads, starred };
    Ok(Plan {
        account: Some(account.id),
        audit: format!("threads={} starred={starred}", action.threads().len()),
        confirm: None,
        run: Box::new(move |ctx| applied(ctx, &action)),
    })
}

pub(super) fn trash(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: ThreadsArgs = parse(args)?;
    let account = resolve_account(ctx, a.account.as_deref())?;
    let threads = resolve_threads(ctx, account.id, &a.thread_ids.into_vec())?;
    const LISTED: usize = 25;
    let mut lines: Vec<String> = threads
        .iter()
        .take(LISTED)
        .map(|t| {
            let from = t.participants.first().map(address).unwrap_or_default();
            format!(
                "{} ({}{}{})",
                truncate_chars(t.subject.trim(), 100),
                truncate_chars(&from, 60),
                if from.is_empty() { "" } else { ", " },
                iso(t.last_date)
            )
        })
        .collect();
    if threads.len() > LISTED {
        lines.push(format!("and {} more", threads.len() - LISTED));
    }
    let n = threads.len();
    let confirm = Confirm {
        summary: format!(
            "Move {n} {} to Trash in {}",
            if n == 1 {
                "conversation"
            } else {
                "conversations"
            },
            account.label()
        ),
        details: vec![
            detail("Account", account.email.clone()),
            detail("Conversations", lines.join("\n")),
        ],
        binding: Value::Null,
    };
    let action = MailAction::Trash {
        threads: keys(&threads),
    };
    Ok(Plan {
        account: Some(account.id),
        audit: format!("threads={n}"),
        confirm: Some(confirm),
        run: Box::new(move |ctx| {
            let receipt = ctx.apply(&action)?;
            Ok(Output::trusted(json!({
                "status": "ok",
                "result": receipt.description,
                "threads": n,
                "changed": receipt.affected,
                "note": "Gmail deletes trashed mail after 30 days; until then the user can restore it from Trash in RumoMail.",
            })))
        }),
    })
}

// ---------------------------------------------------------------------------
// Snooze and mute
// ---------------------------------------------------------------------------

/// Longest relative snooze: two years, the same bound as an absolute time.
const MAX_SNOOZE_MINUTES: u64 = 366 * 24 * 60 * 2;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SnoozeArgs {
    account: Option<String>,
    thread_ids: OneOrMany,
    until: Option<String>,
    for_minutes: Option<u64>,
}

pub(super) fn snooze(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: SnoozeArgs = parse(args)?;
    let account = resolve_account(ctx, a.account.as_deref())?;
    require_feature(ctx, &account, Feature::UserLabels)?;
    let threads = keys(&resolve_threads(ctx, account.id, &a.thread_ids.into_vec())?);
    let now = rumomail_core::Timestamp::now();
    let wake_at = match (a.until.as_deref(), a.for_minutes) {
        (Some(until), None) => parse_time("until", until)?,
        (None, Some(minutes)) => {
            if !(1..=MAX_SNOOZE_MINUTES).contains(&minutes) {
                return Err(ToolError::invalid(format!(
                    "for_minutes must be between 1 and {MAX_SNOOZE_MINUTES}"
                )));
            }
            now.plus(std::time::Duration::from_secs(minutes * 60))
        }
        _ => {
            return Err(ToolError::invalid(
                "pass exactly one of \"until\" (RFC 3339 date-time) or \"for_minutes\"",
            ));
        }
    };
    rumomail_core::snooze::validate_wake_time(wake_at, now)?;
    let n = threads.len();
    let action = MailAction::Snooze { threads, wake_at };
    Ok(Plan {
        account: Some(account.id),
        audit: format!("threads={n} until={}", iso(wake_at)),
        confirm: None,
        run: Box::new(move |ctx| {
            let receipt = ctx.apply(&action)?;
            Ok(Output::trusted(json!({
                "status": "ok",
                "result": receipt.description,
                "threads": n,
                "changed": receipt.affected,
                "wakes_at": iso(wake_at),
                "note": "The conversations left the Inbox and carry the label Romail/Snoozed. They return to the top of the Inbox at wakes_at, provided RumoMail is running on this Mac then (otherwise at its next start).",
            })))
        }),
    })
}

pub(super) fn unsnooze(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: ThreadsArgs = parse(args)?;
    let account = resolve_account(ctx, a.account.as_deref())?;
    let threads = keys(&resolve_threads(ctx, account.id, &a.thread_ids.into_vec())?);
    let action = MailAction::Unsnooze { threads };
    Ok(Plan {
        account: Some(account.id),
        audit: format!("threads={}", action.threads().len()),
        confirm: None,
        run: Box::new(move |ctx| applied(ctx, &action)),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MuteArgs {
    account: Option<String>,
    thread_ids: OneOrMany,
    muted: Option<bool>,
}

pub(super) fn mute(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: MuteArgs = parse(args)?;
    let account = resolve_account(ctx, a.account.as_deref())?;
    let muted = a.muted.unwrap_or(true);
    if muted {
        require_feature(ctx, &account, Feature::UserLabels)?;
    }
    let threads = keys(&resolve_threads(ctx, account.id, &a.thread_ids.into_vec())?);
    let action = MailAction::SetMuted { threads, muted };
    Ok(Plan {
        account: Some(account.id),
        audit: format!("threads={} muted={muted}", action.threads().len()),
        confirm: None,
        run: Box::new(move |ctx| applied(ctx, &action)),
    })
}

// ---------------------------------------------------------------------------
// modify_labels
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModifyLabelsArgs {
    account: Option<String>,
    thread_ids: OneOrMany,
    #[serde(default)]
    add: OneOrMany,
    #[serde(default)]
    remove: OneOrMany,
}

enum Target {
    Label(LabelId, String),
    Shared(SharedLabelId, String),
}

fn resolve_target(
    index: &LabelIndex,
    shared: &[SharedLabel],
    account: AccountId,
    spec: &str,
) -> ToolResult<Target> {
    let spec = spec.trim();
    let unknown = || {
        ToolError::invalid(format!(
            "unknown label \"{}\" (see list_labels; create it with create_label)",
            truncate_chars(spec, 80)
        ))
    };
    if spec.starts_with("shared:") {
        return find_shared(shared, spec)
            .map(|s| Target::Shared(s.id, s.name.clone()))
            .ok_or_else(unknown);
    }
    if let Some(l) = index.find(account, spec) {
        let shown = match l.kind {
            LabelKind::User => l.name.clone(),
            LabelKind::System => l.id.as_str().to_owned(),
        };
        return Ok(Target::Label(l.id.clone(), shown));
    }
    if let Some(id) = system_label_id(spec) {
        return Ok(Target::Label(LabelId::new(id), id.to_owned()));
    }
    find_shared(shared, spec)
        .map(|s| Target::Shared(s.id, s.name.clone()))
        .ok_or_else(unknown)
}

/// System labels `modify_labels` must not touch: Trash and Spam would bypass
/// the guarded `trash` tool, the others are not settable in Gmail.
fn forbidden_label(id: &str) -> Option<&'static str> {
    use system_labels::*;
    match id {
        TRASH | SPAM => Some(
            "Trash and Spam cannot be changed with modify_labels (use the trash tool; restoring is done in RumoMail)",
        ),
        DRAFT | SENT | CHAT | ALL_MAIL => Some("this system label cannot be added or removed"),
        _ => None,
    }
}

pub(super) fn modify_labels(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: ModifyLabelsArgs = parse(args)?;
    let account = resolve_account(ctx, a.account.as_deref())?;
    let threads = keys(&resolve_threads(ctx, account.id, &a.thread_ids.into_vec())?);
    let (add, remove) = (a.add.into_vec(), a.remove.into_vec());
    if add.is_empty() && remove.is_empty() {
        return Err(ToolError::invalid(
            "pass at least one label in \"add\" or \"remove\"",
        ));
    }
    if add.len() + remove.len() > 50 {
        return Err(ToolError::invalid("too many labels (max 50 per call)"));
    }
    let index = LabelIndex::load(ctx, std::slice::from_ref(&account))?;
    let shared = shared_labels(ctx);
    let mut delta = LabelDelta::default();
    let (mut shared_add, mut shared_remove) = (Vec::new(), Vec::new());
    let (mut added, mut removed) = (Vec::new(), Vec::new());
    for (specs, adding) in [(&add, true), (&remove, false)] {
        for spec in specs {
            match resolve_target(&index, &shared, account.id, spec)? {
                Target::Label(id, shown) => {
                    if let Some(why) = forbidden_label(id.as_str()) {
                        return Err(ToolError::invalid(format!("{shown}: {why}")));
                    }
                    // (A12) RumoMail's own labels are set by snooze and mute
                    // only, which also keep their wake times and filters.
                    if rumomail_core::labels::ReservedLabel::is_reserved_name(&shown) {
                        return Err(ToolError::invalid(format!(
                            "{shown}: this label belongs to RumoMail; use the snooze, unsnooze or mute tools"
                        )));
                    }
                    let list = if adding {
                        &mut delta.add
                    } else {
                        &mut delta.remove
                    };
                    if !list.contains(&id) {
                        list.push(id);
                    }
                    (if adding { &mut added } else { &mut removed }).push(shown);
                }
                Target::Shared(id, shown) => {
                    let list = if adding {
                        &mut shared_add
                    } else {
                        &mut shared_remove
                    };
                    if !list.contains(&id) {
                        list.push(id);
                    }
                    (if adding { &mut added } else { &mut removed })
                        .push(format!("shared:{shown}"));
                }
            }
        }
    }
    if let Some(both) = delta.add.iter().find(|id| delta.remove.contains(id)) {
        return Err(ToolError::invalid(format!(
            "label {both} is in both \"add\" and \"remove\""
        )));
    }
    let n = threads.len();
    Ok(Plan {
        account: Some(account.id),
        audit: format!(
            "threads={n} add=[{}] remove=[{}]",
            added.join(","),
            removed.join(",")
        ),
        confirm: None,
        run: Box::new(move |ctx| {
            let mut changed = 0;
            if !delta.is_empty() {
                changed += ctx
                    .apply(&MailAction::ModifyLabels {
                        threads: threads.clone(),
                        delta,
                    })?
                    .affected;
            }
            if !(shared_add.is_empty() && shared_remove.is_empty()) {
                changed += ctx
                    .apply(&MailAction::ModifySharedLabels {
                        threads,
                        add: shared_add,
                        remove: shared_remove,
                    })?
                    .affected;
            }
            let mut m = Map::new();
            m.insert("status".into(), json!("ok"));
            m.insert("threads".into(), json!(n));
            m.insert("changed".into(), json!(changed));
            put(&mut m, "added", json!(added));
            put(&mut m, "removed", json!(removed));
            Ok(Output::trusted(Value::Object(m)))
        }),
    })
}

// ---------------------------------------------------------------------------
// Labels
// ---------------------------------------------------------------------------

fn parse_color(color: &str) -> ToolResult<LabelColor> {
    LabelColor::from_background(color.trim()).ok_or_else(|| {
        ToolError::invalid(format!(
            "\"{}\" is not a colour (use \"#rrggbb\")",
            truncate_chars(color, 20)
        ))
    })
}

fn label_json(account: &Account, l: &rumomail_core::model::Label) -> Value {
    let mut m = Map::new();
    m.insert("account".into(), json!(account.email));
    m.insert("id".into(), json!(l.id));
    m.insert("name".into(), json!(l.display_name()));
    put(
        &mut m,
        "color",
        json!(l.effective_color().map(|c| c.background.clone())),
    );
    Value::Object(m)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateLabelArgs {
    account: Option<String>,
    name: String,
    color: Option<String>,
    show_in_sidebar: Option<bool>,
}

pub(super) fn create_label(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: CreateLabelArgs = parse(args)?;
    let account = resolve_account(ctx, a.account.as_deref())?;
    let name = validate_label_name(&a.name)?;
    let color = a.color.as_deref().map(parse_color).transpose()?;
    let spec = LabelSpec {
        name: name.clone(),
        // The colour is applied as a local override afterwards: Gmail only
        // accepts colours from its own palette.
        color: None,
        show_in_sidebar: a.show_in_sidebar.unwrap_or(true),
    };
    Ok(Plan {
        account: Some(account.id),
        audit: format!("name=\"{}\"", truncate_chars(&name, 100)),
        confirm: None,
        run: Box::new(move |ctx| {
            let mut label = ctx.service.create_label(account.id, &spec)?;
            let mut out = Map::new();
            out.insert("status".into(), json!("created"));
            if let Some(color) = &color {
                match ctx.service.set_label_color(
                    account.id,
                    &label.id,
                    Some(color),
                    ColorTarget::Local,
                ) {
                    Ok(l) => label = l,
                    Err(e) => {
                        out.insert("color_error".into(), json!(e.to_string()));
                    }
                }
            }
            out.insert("label".into(), label_json(&account, &label));
            Ok(Output::trusted(Value::Object(out)))
        }),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetLabelColorArgs {
    account: Option<String>,
    label: Option<String>,
    shared_label: Option<String>,
    color: Option<String>,
    target: Option<ColorTarget>,
}

pub(super) fn set_label_color(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: SetLabelColorArgs = parse(args)?;
    let color = a.color.as_deref().map(parse_color).transpose()?;
    let target = a.target.unwrap_or(ColorTarget::Local);
    match (a.label.as_deref(), a.shared_label.as_deref()) {
        (Some(_), Some(_)) | (None, None) => Err(ToolError::invalid(
            "pass exactly one of \"label\" or \"shared_label\"",
        )),
        (None, Some(spec)) => {
            let shared = shared_labels(ctx);
            let s = find_shared(&shared, spec)
                .ok_or_else(|| ToolError::invalid(format!("unknown shared label \"{spec}\"")))?
                .clone();
            Ok(Plan {
                account: None,
                audit: format!("shared_label=\"{}\"", truncate_chars(&s.name, 100)),
                confirm: None,
                run: Box::new(move |ctx| {
                    let updated = ctx.service.update_shared_label(
                        s.id,
                        &SharedLabelSpec {
                            name: s.name.clone(),
                            color,
                        },
                        target == ColorTarget::Gmail,
                    )?;
                    Ok(Output::trusted(json!({
                        "status": "ok",
                        "shared_label": {
                            "id": updated.id.0,
                            "name": updated.name,
                            "color": updated.color.map(|c| c.background),
                        },
                    })))
                }),
            })
        }
        (Some(spec), None) => {
            let account = resolve_account(ctx, a.account.as_deref())?;
            let index = LabelIndex::load(ctx, std::slice::from_ref(&account))?;
            let label = index
                .find(account.id, spec)
                .ok_or_else(|| {
                    ToolError::invalid(format!(
                        "unknown label \"{}\" (see list_labels)",
                        truncate_chars(spec, 80)
                    ))
                })?
                .clone();
            Ok(Plan {
                account: Some(account.id),
                audit: format!("label=\"{}\"", truncate_chars(label.display_name(), 100)),
                confirm: None,
                run: Box::new(move |ctx| {
                    let updated = ctx.service.set_label_color(
                        account.id,
                        &label.id,
                        color.as_ref(),
                        target,
                    )?;
                    Ok(Output::trusted(json!({
                        "status": "ok",
                        "label": label_json(&account, &updated),
                    })))
                }),
            })
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteLabelArgs {
    account: Option<String>,
    label: String,
}

pub(super) fn delete_label(ctx: &Ctx, args: Value) -> ToolResult<Plan> {
    let a: DeleteLabelArgs = parse(args)?;
    let account = resolve_account(ctx, a.account.as_deref())?;
    let index = LabelIndex::load(ctx, std::slice::from_ref(&account))?;
    let label = index
        .find(account.id, &a.label)
        .ok_or_else(|| {
            ToolError::invalid(format!(
                "unknown label \"{}\" (see list_labels)",
                truncate_chars(&a.label, 80)
            ))
        })?
        .clone();
    if label.kind == LabelKind::System {
        return Err(ToolError::invalid("system labels cannot be deleted"));
    }
    // Where a label is a folder (plain IMAP), the folder is the only place
    // its mail is: say where that mail goes, since deleting moves it.
    let folders_are_labels = !ctx
        .service
        .account_capabilities(account.id)?
        .multiple_labels;
    let kept = if folders_are_labels {
        format!(
            "{} are in this folder; they are moved to the Archive folder before the folder is deleted",
            label.threads_total
        )
    } else {
        format!(
            "{} carry this label; they are kept and only lose the label",
            label.threads_total
        )
    };
    let mut details = vec![
        detail("Account", account.email.clone()),
        detail("Label", label.name.clone()),
        detail("Conversations", kept),
    ];
    let children: Vec<String> = label_descendants(index.labels(account.id), &label.name)
        .into_iter()
        .map(|l| l.name.clone())
        .collect();
    if !children.is_empty() {
        details.push(detail(
            "Sub-labels (kept)",
            truncate_chars(&children.join(", "), 500),
        ));
    }
    if let Some(s) =
        rumomail_core::shared::shared_label_of(&shared_labels(ctx), account.id, &label.id)
    {
        details.push(detail(
            "Shared label",
            format!("unlinks this account from the shared label \"{}\"", s.name),
        ));
    }
    let confirm = Confirm {
        summary: format!(
            "Delete the label \"{}\" in {}",
            truncate_chars(&label.name, 80),
            account.label()
        ),
        details,
        binding: json!({ "label_id": label.id }),
    };
    Ok(Plan {
        account: Some(account.id),
        audit: format!("label=\"{}\"", truncate_chars(&label.name, 100)),
        confirm: Some(confirm),
        run: Box::new(move |ctx| {
            ctx.service.delete_label(account.id, &label.id)?;
            Ok(Output::trusted(json!({
                "status": "deleted",
                "label": label.name,
                "account": account.email,
            })))
        }),
    })
}
